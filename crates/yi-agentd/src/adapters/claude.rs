//! Claude Code adapter: `claude -p --input-format stream-json --output-format stream-json`
//! plus `--permission-prompt-tool stdio`, so permission requests come back over stdin/stdout as control_request(can_use_tool).

use super::{summarize_input, AdapterCmd, JsonProc, Prompt, StartSpec};
use crate::hub::Emitter;
use crate::util::now_ms;
use yi_proto::*;
use serde_json::{json, Value};
use std::collections::HashMap;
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
        a.push(super::system_text(spec));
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
        if spec.read_only_review {
            allow_tools(&mut a, "mcp__yi_session__session_guide");
        } else {
            allow_tools(&mut a, "mcp__yi_session__*");
        }
    }
    if crate::review_mcp::has_in_args(&spec.extra_args) {
        allow_tools(&mut a, "mcp__yi_review__*");
    }
    if crate::console_mcp::has_in_args(&spec.extra_args) {
        if spec.read_only_review {
            allow_tools(&mut a, "mcp__yi_console__yi_guide");
        } else {
            allow_tools(&mut a, "mcp__yi_console__*");
        }
    }
    if spec.read_only_review {
        for rule in [
            "Read",
            "Grep",
            "Glob",
            "LS",
            "Bash(git diff:*)",
            "Bash(git show:*)",
            "Bash(git status:*)",
            "Bash(git log:*)",
            "Bash(git blame:*)",
            "Bash(git grep:*)",
        ] {
            allow_tools(&mut a, rule);
        }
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
fn parse_commands(r: &Value) -> Vec<SlashCommand> {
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
    /// Last rate_limit_event said rejected: (resets at ms, limit type). Reported when the turn fails
    rejected: Option<(Option<i64>, Option<String>)>,
    /// Strictly read-only code review side chat guard
    read_only_review: bool,
    cwd: std::path::PathBuf,
    config_dir: Option<std::path::PathBuf>,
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
            read_only_review: spec.read_only_review,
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
        loop {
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
                        st.interrupting = true;
                        st.req_n += 1;
                        let _ = p.send(&json!({"type":"control_request","request_id":format!("int{}", st.req_n),
                            "request":{"subtype":"interrupt"}})).await;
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
            if let Some(fb) = fallback {
                if let Some(first) = st.queue.first_mut() {
                    let clean = crate::hub::strip_handoff_prefix(&first.text).to_string();
                    first.text = if clean.is_empty() {
                        fb
                    } else {
                        format!("{fb}\n\n{clean}")
                    };
                    em.fork_fallback(None);
                } else {
                    em.fork_fallback(Some(fb));
                }
            } else {
                em.fork_fallback(None);
            }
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

fn permission_response(st: &mut State, request_id: &str, option_id: &str, answers: &[QuestionAnswer]) -> Option<Value> {
    let pp = st.perms.remove(request_id)?;
    let response = match option_id {
        // AskUserQuestion: fill answers as "question text -> answer", so the model sees them in the tool result
        QUESTION_ANSWER if !pp.questions.is_empty() => {
            let mut map = serde_json::Map::new();
            for q in &pp.questions {
                let a = super::answer_text(q, answers);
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
                    em.background_tasks(st.tasks.clone());
                }
                "task_notification" => {
                    if let Some(ev) = task_notice(&st.tasks, v) {
                        em.event(ev);
                    }
                    // Normally a background_tasks_changed follows, but don't count on it: an ended task leaves the list now
                    if matches!(v["status"].as_str(), Some("completed" | "failed" | "stopped" | "killed")) {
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
                crate::skills::classify_commands(ToolKind::Claude, &mut cmds, &st.cwd, st.config_dir.as_deref());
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
            let e = &v["event"];
            match e["type"].as_str().unwrap_or("") {
                "message_start" => {
                    st.msg_id = e["message"]["id"].as_str().unwrap_or("").to_string();
                }
                "content_block_delta" if e["delta"]["type"] == "text_delta" => {
                    if let Some(t) = e["delta"]["text"].as_str() {
                        em.event(EventBody::AssistantDelta {
                            id: st.msg_id.clone(),
                            delta: t.to_string(),
                        });
                    }
                }
                "content_block_delta" if e["delta"]["type"] == "thinking_delta" => {
                    if let Some(t) = e["delta"]["thinking"].as_str() {
                        em.event(EventBody::ThinkingDelta {
                            id: st.msg_id.clone(),
                            delta: t.to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
        "assistant" => {
            // Messages inside a subagent (Task) carry parent_tool_use_id; not expanded for now, to avoid flooding
            if !v["parent_tool_use_id"].is_null() {
                return out;
            }
            let msg = &v["message"];
            let mid = msg["id"].as_str().unwrap_or("").to_string();
            for block in msg["content"].as_array().into_iter().flatten() {
                let n = st.block_n.entry(mid.clone()).or_insert(0);
                *n += 1;
                let bid = format!("{mid}:{n}");
                for ev in blocks_to_events(block, &bid) {
                    em.event(ev);
                }
            }
        }
        "user" => {
            if !v["parent_tool_use_id"].is_null() {
                return out;
            }
            if set_output_files(&mut st.tasks, &v["message"]["content"]) {
                em.background_tasks(st.tasks.clone());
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
                "can_use_tool" if !st.read_only_review && em.desktop_tool_allowed(req["tool_name"].as_str().unwrap_or("")) => {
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
                        options: super::question_options(),
                        questions,
                    });
                }
                "can_use_tool" => {
                    let name = req["tool_name"].as_str().unwrap_or("tool").to_string();
                    let input = req["input"].clone();
                    if st.read_only_review {
                        let desc = req["description"].as_str().unwrap_or("");
                        match super::review_guard::classify_review_action(&name, None, desc, &input) {
                            super::review_guard::ReviewGuardDecision::Allow => {
                                out.push(json!({"type":"control_response","response":{
                                    "subtype":"success","request_id":rid,"response":{"behavior":"allow","updatedInput":input}}}));
                                return out;
                            }
                            super::review_guard::ReviewGuardDecision::Deny(msg) => {
                                out.push(json!({"type":"control_response","response":{
                                    "subtype":"success","request_id":rid,"response":{"behavior":"deny","message":msg}}}));
                                return out;
                            }
                            super::review_guard::ReviewGuardDecision::Ask => {}
                        }
                    }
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
                if rejected.is_some() || super::is_usage_limit_text(&msg) {
                    let (resets_at, limit) = rejected.unwrap_or_default();
                    em.event(EventBody::error(msg));
                    em.event(super::limit_hit(resets_at, limit));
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

/// Blank or only zero-width characters (models occasionally emit a long run, which shows as an empty message)
fn is_blank(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_whitespace() || matches!(c, '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}'))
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

/// tasks in background_tasks_changed are all current background tasks; existing ones keep their discovery time and output file
fn merge_tasks(old: &[BackgroundTask], tasks: &Value, now: i64) -> Vec<BackgroundTask> {
    tasks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let id = t["task_id"].as_str()?;
            let prev = old.iter().find(|o| o.id == id);
            Some(BackgroundTask {
                id: id.to_string(),
                kind: t["task_type"].as_str().unwrap_or("").to_string(),
                description: t["description"].as_str().unwrap_or("").to_string(),
                started_at: prev.map(|p| p.started_at).unwrap_or(now),
                output_file: prev.and_then(|p| p.output_file.clone()),
                unstoppable: false,
            })
        })
        .collect()
}

/// The tool_result of a background command names the output file:
/// "Command running in background with ID: xxx. Output is being written to: /path/xxx.output. ..."
fn set_output_files(tasks: &mut [BackgroundTask], content: &Value) -> bool {
    let mut changed = false;
    for item in content.as_array().into_iter().flatten() {
        let text = match &item["content"] {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
            _ => continue,
        };
        let Some(rest) = text.split("Output is being written to: ").nth(1) else {
            continue;
        };
        let Some(end) = rest.find(".output") else {
            continue;
        };
        let path = &rest[..end + ".output".len()];
        for t in tasks.iter_mut() {
            if t.output_file.is_none() && text.contains(&format!("ID: {}.", t.id)) {
                t.output_file = Some(path.to_string());
                changed = true;
            }
        }
    }
    changed
}

/// Leave a line in the chat when a background task ends
fn task_notice(tasks: &[BackgroundTask], v: &Value) -> Option<EventBody> {
    let id = v["task_id"].as_str()?;
    let what = tasks
        .iter()
        .find(|t| t.id == id)
        .map(|t| t.description.clone())
        .filter(|d| !d.is_empty())
        .or_else(|| v["summary"].as_str().map(str::to_string))
        .unwrap_or_else(|| id.to_string());
    let status = v["status"].as_str().unwrap_or("");
    Some(super::bg_task_event(status, &what, false))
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
        let changed = json!([{"task_id":"bheoe6moo","run_id":"r","task_type":"local_bash","description":"Sleep 4 seconds"}]);
        let mut tasks = merge_tasks(&[], &changed, 100);
        assert_eq!(tasks.len(), 1);
        assert_eq!((tasks[0].kind.as_str(), tasks[0].started_at), ("local_bash", 100));

        let content = json!([{"tool_use_id":"toolu_1","type":"tool_result","content":"Command running in background with ID: bheoe6moo. Output is being written to: /tmp/claude-0/x/tasks/bheoe6moo.output. You will be notified when it completes.","is_error":false}]);
        assert!(set_output_files(&mut tasks, &content));
        assert_eq!(tasks[0].output_file.as_deref(), Some("/tmp/claude-0/x/tasks/bheoe6moo.output"));
        assert!(!set_output_files(&mut tasks, &content));

        // Another list change: discovery time and output file are kept
        let again = merge_tasks(&tasks, &changed, 999);
        assert_eq!(again[0].started_at, 100);
        assert!(again[0].output_file.is_some());
        assert!(merge_tasks(&again, &json!([]), 999).is_empty());

        let n = json!({"type":"system","subtype":"task_notification","task_id":"bheoe6moo","status":"stopped","summary":"x"});
        assert!(matches!(
            task_notice(&tasks, &n),
            Some(EventBody::System { text, detail: Some(d) })
                if text == "Background task stopped: Sleep 4 seconds" && d.key == "bgTask.stopped"
        ));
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
            read_only_review: false,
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
        rev.read_only_review = true;
        rev.extra_args = vec!["--mcp-config".into(), "{\"mcpServers\":{\"yi_review\":{}}}".into()];
        let args_rev = build_args(&rev);
        assert!(args_rev.iter().any(|a| a.contains("mcp__yi_review__*")));
        assert!(args_rev.iter().any(|a| a.contains("Bash(git diff:*)")));
    }

    #[test]
    fn read_only_review_guard_in_claude_adapter() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        hub.session_mcp.ensure_session("s").unwrap();
        let mut st = State { read_only_review: true, ..Default::default() };
        let read_req = json!({
            "type": "control_request",
            "request_id": "r1",
            "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "git diff HEAD" } }
        });
        let out_read = handle(&mut st, &read_req, &em);
        assert_eq!(out_read[0]["response"]["response"]["behavior"], "allow");
        assert!(st.perms.is_empty());

        let write_req = json!({
            "type": "control_request",
            "request_id": "r2",
            "request": { "subtype": "can_use_tool", "tool_name": "Edit", "input": { "file_path": "a.rs" } }
        });
        let out_write = handle(&mut st, &write_req, &em);
        assert_eq!(out_write[0]["response"]["response"]["behavior"], "deny");
        assert!(st.perms.is_empty());

        let sess_read_req = json!({
            "type": "control_request",
            "request_id": "r_sr",
            "request": { "subtype": "can_use_tool", "tool_name": "mcp__yi_session__session_call", "input": { "action": "read" } }
        });
        let out_sess_read = handle(&mut st, &sess_read_req, &em);
        assert_eq!(out_sess_read[0]["response"]["response"]["behavior"], "allow");

        let sess_rename_req = json!({
            "type": "control_request",
            "request_id": "r_sn",
            "request": { "subtype": "can_use_tool", "tool_name": "mcp__yi_session__session_call", "input": { "action": "rename", "args": { "title": "hijack" } } }
        });
        let out_sess_rename = handle(&mut st, &sess_rename_req, &em);
        assert_eq!(out_sess_rename[0]["response"]["response"]["behavior"], "deny");

        let rev_diff_req = json!({
            "type": "control_request",
            "request_id": "r_rv",
            "request": { "subtype": "can_use_tool", "tool_name": "mcp__yi_review__review_diff", "input": {} }
        });
        let out_rev_diff = handle(&mut st, &rev_diff_req, &em);
        assert_eq!(out_rev_diff[0]["response"]["response"]["behavior"], "allow");

        let ask_req = json!({
            "type": "control_request",
            "request_id": "r3",
            "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "cargo test" } }
        });
        let out_ask = handle(&mut st, &ask_req, &em);
        assert!(out_ask.is_empty());
        assert!(st.perms.contains_key("r3"));
        let evs = hub.store.events_since("s", 0, 20).unwrap();
        assert_eq!(evs.len(), 1);
        hub.session_mcp.remove_session("s");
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
