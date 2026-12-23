//! Standalone Amp CLI adapter (`amp --execute --stream-json --stream-json-input --stream-json-thinking --no-archive-after-execute`).
//!
//! Amp emits Claude-Code-compatible NDJSON events over stdout and accepts NDJSON user messages
//! on stdin. Tool names are normalized inside this adapter before emitting `EventBody::ToolCall`.

use crate::adapters::{
    acp_client_mcp_notice, acp_memory_notice, acp_system_notice, is_usage_limit_text, limit_hit,
    summarize_input, AdapterCmd, JsonProc, Prompt, StartSpec,
};
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::sync::mpsc;
use yi_proto::*;

/// Normalize Amp tool names into canonical Yi Console names so ChatView needs zero agent-specific rules.
pub(crate) fn normalize_tool_name(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "bash" | "shell" | "run_command" | "execute_command" | "terminal" => "Bash".into(),
        "read" | "read_file" | "view_file" | "get_file" => "Read".into(),
        "edit" | "edit_file" | "apply_patch" | "patch_file" | "str_replace" | "update_file" => {
            "Update".into()
        }
        "write" | "create_file" | "write_file" => "Write".into(),
        "grep" | "ripgrep" | "search_content" | "search_files" => "Grep".into(),
        "glob" | "find_files" | "list_directory" | "ls" => "Glob".into(),
        "web_fetch" | "read_web_page" | "fetch_url" => "WebFetch".into(),
        "web_search" | "search_web" => "WebSearch".into(),
        "task" | "oracle" | "librarian" | "subagent" => "Agent".into(),
        "todo_write" | "todowrite" => "TodoWrite".into(),
        _ => trimmed.to_string(),
    }
}

/// Known Amp CLI named modes passed via `--mode <mode>` (all other non-empty values are passed
/// via `--model <value>` so bare API model IDs are never rejected as invalid `--mode` values).
pub(crate) fn is_amp_named_mode(m: &str) -> bool {
    matches!(
        m.trim().to_ascii_lowercase().as_str(),
        "smart" | "rush" | "deep" | "free" | "large" | "low" | "medium" | "high" | "ultra" | "default" | "claude-code"
    )
}

pub(crate) fn build_args(spec: &StartSpec) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let resuming = spec
        .resume
        .as_deref()
        .map(str::trim)
        .filter(|s| super::history::is_valid_amp_thread_id(s));
    if let Some(tid) = resuming {
        a.extend(["threads".into(), "continue".into(), tid.to_string()]);
    }
    a.extend([
        "--execute".into(),
        "--stream-json".into(),
        "--stream-json-input".into(),
        "--stream-json-thinking".into(),
        "--no-archive-after-execute".into(),
    ]);
    let mut has_explicit_model = false;
    if let Some(m) = spec.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if is_amp_named_mode(m) {
            a.extend(["--mode".into(), m.to_string()]);
        } else {
            a.extend(["--model".into(), m.to_string()]);
            has_explicit_model = m.contains('/');
        }
    }
    // Amp CLI forbids `--effort` when continuing an existing thread.
    if has_explicit_model && resuming.is_none() {
        if let Some(e) = spec
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            a.extend(["--effort".into(), e.to_string()]);
        }
    }
    if spec.permission_mode == "bypass"
        && !spec
            .extra_args
            .iter()
            .any(|x| x == "--dangerously-allow-all")
    {
        a.push("--dangerously-allow-all".into());
    }
    a.extend(spec.extra_args.iter().cloned());
    a
}

fn build_user_message_json(p: &Prompt, prefix_notices: &[String]) -> Value {
    let mut content: Vec<Value> = Vec::new();
    let mut full_text = String::new();
    for notice in prefix_notices {
        if !notice.trim().is_empty() {
            full_text.push_str(notice);
            full_text.push_str("\n\n");
        }
    }
    full_text.push_str(&p.text);
    if !full_text.is_empty() || p.images.is_empty() {
        content.push(json!({"type": "text", "text": full_text}));
    }
    for img in &p.images {
        content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.mime_type,
                "data": img.data,
            }
        }));
    }
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content,
        }
    })
}

fn extract_usage(u: &Value, cost_usd: f64) -> Option<Usage> {
    if !u.is_object() && cost_usd <= 0.0 {
        return None;
    }
    let usage = Usage {
        input_tokens: u["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: u["output_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: u["cache_read_input_tokens"].as_u64().unwrap_or(0),
        cache_write_tokens: u["cache_creation_input_tokens"].as_u64().unwrap_or(0),
        cost_usd: if cost_usd.is_finite() && cost_usd > 0.0 {
            cost_usd
        } else {
            0.0
        },
        credits: 0.0,
    };
    if usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_write_tokens
        == 0
        && usage.cost_usd <= 0.0
    {
        None
    } else {
        Some(usage)
    }
}

pub(crate) fn flatten_tool_result_content(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(|item| {
                item["text"]
                    .as_str()
                    .or_else(|| item.as_str())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(obj) = v.as_object() {
        if let Some(s) = obj.get("output").and_then(Value::as_str) {
            return s.to_string();
        }
        if let Some(s) = obj.get("text").and_then(Value::as_str) {
            return s.to_string();
        }
        if let Some(s) = obj.get("message").and_then(Value::as_str) {
            return s.to_string();
        }
    }
    if v.is_null() {
        String::new()
    } else {
        v.to_string()
    }
}

#[derive(Default)]
struct AmpState {
    thread_id: Option<String>,
    /// User-selected mode/model from `StartSpec` / `SetModel`.
    model: Option<String>,
    /// Underlying API model reported in the stream (used for TurnEnd attribution without
    /// overwriting the user's `--mode` choice in Hub).
    reported_model: Option<String>,
    in_turn: bool,
    interrupting: bool,
    emitted_usage_this_turn: bool,
    seq: u64,
    seen_tools: HashMap<String, String>,
    seen_msg_usage: HashMap<String, Usage>,
    queue: Vec<Prompt>,
    needs_restart: bool,
}

fn usage_delta(prev: Option<&Usage>, cur: &Usage) -> Option<Usage> {
    let d = match prev {
        Some(p) => Usage {
            input_tokens: cur.input_tokens.saturating_sub(p.input_tokens),
            output_tokens: cur.output_tokens.saturating_sub(p.output_tokens),
            cache_read_tokens: cur.cache_read_tokens.saturating_sub(p.cache_read_tokens),
            cache_write_tokens: cur.cache_write_tokens.saturating_sub(p.cache_write_tokens),
            cost_usd: if cur.cost_usd > p.cost_usd {
                cur.cost_usd - p.cost_usd
            } else {
                0.0
            },
            credits: if cur.credits > p.credits {
                cur.credits - p.credits
            } else {
                0.0
            },
        },
        None => cur.clone(),
    };
    if d.input_tokens + d.output_tokens + d.cache_read_tokens + d.cache_write_tokens == 0
        && d.cost_usd <= 0.0
        && d.credits <= 0.0
    {
        None
    } else {
        Some(d)
    }
}

fn handle_stream_line(v: &Value, st: &mut AmpState, last_cost: &mut f64, em: &Emitter) {
    match v["type"].as_str().unwrap_or("") {
        "system" => {
            if let Some(sid) = v["session_id"]
                .as_str()
                .or_else(|| v["thread_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                st.thread_id = Some(sid.to_string());
                em.external_id(sid);
            }
            if let Some(m) = v["model"].as_str().filter(|s| !s.is_empty()) {
                st.reported_model = Some(m.to_string());
                if st.model.is_none() && (m.contains('/') || is_amp_named_mode(m)) {
                    st.model = Some(m.to_string());
                    em.model(m);
                }
            }
        }
        "assistant" => {
            let msg = &v["message"];
            let msg_id = msg["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    st.seq += 1;
                    format!("amp-msg-{}", st.seq)
                });
            if let Some(m) = msg["model"].as_str().filter(|s| !s.is_empty()) {
                st.reported_model = Some(m.to_string());
                if st.model.is_none() && (m.contains('/') || is_amp_named_mode(m)) {
                    st.model = Some(m.to_string());
                    em.model(m);
                }
            }
            // Amp CLI reports real token usage on `assistant.message.usage` (not on `result`).
            // Deduplicate / diff by `msg_id` so streamed snapshots of the same message never double-count.
            if let Some(cur_usage) = extract_usage(&msg["usage"], 0.0) {
                let prev = st.seen_msg_usage.get(&msg_id);
                if let Some(delta) = usage_delta(prev, &cur_usage) {
                    st.emitted_usage_this_turn = true;
                    em.event(EventBody::Usage { usage: delta });
                }
                let entry = st.seen_msg_usage.entry(msg_id.clone()).or_default();
                entry.input_tokens = entry.input_tokens.max(cur_usage.input_tokens);
                entry.output_tokens = entry.output_tokens.max(cur_usage.output_tokens);
                entry.cache_read_tokens = entry.cache_read_tokens.max(cur_usage.cache_read_tokens);
                entry.cache_write_tokens =
                    entry.cache_write_tokens.max(cur_usage.cache_write_tokens);
            }
            let mut has_tool_use = false;
            if let Some(blocks) = msg["content"].as_array() {
                for (idx, b) in blocks.iter().enumerate() {
                    let bid = format!("{msg_id}-{idx}");
                    match b["type"].as_str().unwrap_or("") {
                        "thinking" => {
                            if let Some(t) = b["thinking"]
                                .as_str()
                                .or_else(|| b["text"].as_str())
                                .filter(|s| !s.trim().is_empty())
                            {
                                em.event(EventBody::Thinking {
                                    id: bid,
                                    text: t.to_string(),
                                });
                            }
                        }
                        "text" => {
                            if let Some(t) = b["text"].as_str().filter(|s| !s.is_empty()) {
                                em.event(EventBody::AssistantText {
                                    id: bid,
                                    text: t.to_string(),
                                });
                            }
                        }
                        "tool_use" => {
                            has_tool_use = true;
                            let cid = b["id"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or(bid);
                            let raw_name = b["name"].as_str().unwrap_or("tool");
                            let name = normalize_tool_name(raw_name);
                            let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                            let title = summarize_input(&name, &input);
                            st.seen_tools.insert(cid.clone(), name.clone());
                            em.event(EventBody::ToolCall {
                                id: cid,
                                name,
                                title,
                                input,
                                diffs: vec![],
                            });
                        }
                        _ => {}
                    }
                }
            }
            // In `--execute --stream-json --stream-json-input` persistent multi-turn mode,
            // Amp only emits `{"type":"result"}` after stdin closes (EOF). Live turns complete
            // on the top-level `assistant` frame with a terminal `stop_reason` (e.g. `end_turn`).
            let is_top_level = v.get("parent_tool_use_id").is_none_or(Value::is_null);
            let stop_reason = msg["stop_reason"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let is_terminal_stop = stop_reason.is_some_and(|sr| {
                !sr.eq_ignore_ascii_case("tool_use") && !sr.eq_ignore_ascii_case("pause_turn")
            });
            if st.in_turn && is_top_level && !has_tool_use && is_terminal_stop {
                st.in_turn = false;
                st.interrupting = false;
                st.emitted_usage_this_turn = false;
                em.event(EventBody::TurnEnd {
                    stop_reason: stop_reason.map(str::to_string),
                    model: st.reported_model.clone().or_else(|| st.model.clone()),
                });
            }
        }
        "user" => {
            if let Some(blocks) = v["message"]["content"].as_array() {
                for b in blocks {
                    if b["type"].as_str() == Some("tool_result") {
                        let cid = b["tool_use_id"]
                            .as_str()
                            .or_else(|| b["toolUseID"].as_str())
                            .unwrap_or("")
                            .to_string();
                        if cid.is_empty() {
                            continue;
                        }
                        let output = flatten_tool_result_content(&b["content"]);
                        let is_error = b["is_error"].as_bool().unwrap_or(false)
                            || b["isError"].as_bool().unwrap_or(false);
                        em.event(EventBody::ToolResult {
                            id: cid,
                            output,
                            is_error,
                        });
                    }
                }
            }
        }
        "result" => {
            if let Some(sid) = v["session_id"]
                .as_str()
                .or_else(|| v["thread_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                st.thread_id = Some(sid.to_string());
                em.external_id(sid);
            }
            let total_cost = v["total_cost_usd"]
                .as_f64()
                .or_else(|| v["cost_usd"].as_f64())
                .unwrap_or(0.0);
            let delta_cost = if total_cost.is_finite() && total_cost > 0.0 {
                let d = if total_cost >= *last_cost {
                    total_cost - *last_cost
                } else {
                    // Counter reset below previous value: treat `total_cost` as the new turn delta.
                    total_cost
                };
                *last_cost = total_cost;
                d
            } else {
                0.0
            };
            let was_in_turn = st.in_turn;
            // Fallback to `result.usage` only if still in-turn and assistant messages did not
            // already emit tokens; still emit `delta_cost` if cost increased.
            if was_in_turn && !st.emitted_usage_this_turn {
                if let Some(usage) = extract_usage(&v["usage"], delta_cost) {
                    st.emitted_usage_this_turn = true;
                    em.event(EventBody::Usage { usage });
                }
            } else if delta_cost > 0.0 {
                em.event(EventBody::Usage {
                    usage: Usage {
                        cost_usd: delta_cost,
                        ..Default::default()
                    },
                });
            }
            let is_error = v["is_error"].as_bool().unwrap_or(false)
                || v["subtype"].as_str().is_some_and(|s| s.starts_with("error"));
            if is_error && !st.interrupting {
                let msg = v["error"]
                    .as_str()
                    .or_else(|| v["result"].as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Amp turn failed");
                if is_usage_limit_text(msg) {
                    em.event(limit_hit(None, None));
                } else {
                    em.event(EventBody::error(msg.to_string()));
                }
            }
            let stop_reason = v["subtype"]
                .as_str()
                .map(str::to_string)
                .or_else(|| is_error.then(|| "error".to_string()));
            st.in_turn = false;
            st.interrupting = false;
            st.emitted_usage_this_turn = false;
            if was_in_turn {
                // Do NOT call `em.status(SessionStatus::Idle, None)` after `TurnEnd`: Hub::after_turn
                // synchronously pops queued messages and sets Running if another turn is queued.
                em.event(EventBody::TurnEnd {
                    stop_reason,
                    model: st.reported_model.clone().or_else(|| st.model.clone()),
                });
            }
        }
        _ => {}
    }
}

async fn send_prompt(
    p: &mut JsonProc,
    st: &mut AmpState,
    em: &Emitter,
    prompt: Prompt,
    pending_notices: &mut Vec<String>,
) -> bool {
    let notices = std::mem::take(pending_notices);
    let payload = build_user_message_json(&prompt, &notices);
    st.in_turn = true;
    em.status(SessionStatus::Running, None);
    if let Err(e) = p.send(&payload).await {
        em.event(EventBody::error_coded(
            ErrorDetail::new("agent.writeFailed")
                .param("agent", "amp")
                .param("cause", e.to_string()),
            format!("Failed to write to amp: {e}"),
        ));
        st.in_turn = false;
        em.event(EventBody::TurnEnd {
            stop_reason: Some("error".into()),
            model: st.reported_model.clone().or_else(|| st.model.clone()),
        });
        return false;
    }
    true
}

/// Snapshot of launch parameters that actually affect the `amp` CLI arguments.
#[derive(PartialEq, Eq)]
struct LaunchKey {
    model: Option<String>,
    effort: Option<String>,
    permission_mode: String,
}

impl LaunchKey {
    fn from_spec(spec: &StartSpec, has_thread: bool) -> Self {
        let model = spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let has_explicit_model = model.as_deref().is_some_and(|m| m.contains('/'));
        // `--effort` is only passed when starting a brand-new thread with an explicit `provider/model`.
        let effort = if has_explicit_model && !has_thread {
            spec.effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        Self {
            model,
            effort,
            permission_mode: spec.permission_mode.clone(),
        }
    }

    /// Compare two launch configs: once a thread exists, `--effort` is not supported on
    /// `threads continue`, so ignore `effort` on both sides to prevent spurious restarts after
    /// Turn 1 acquires a `thread_id`.
    fn differs(&self, other: &Self, has_thread: bool) -> bool {
        if has_thread {
            self.model != other.model || self.permission_mode != other.permission_mode
        } else {
            self != other
        }
    }
}

/// Detect Amp dropping out of `--stream-json` mode into its interactive browser device-login
/// flow or exiting with an invalid/missing `AMP_API_KEY` error on stdout/stderr.
fn is_amp_login_prompt(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("no api key found")
        || low.contains("starting login flow")
        || low.contains("waiting for confirmation in the browser")
        || low.contains("invalid or missing api key")
        || low.contains("run 'amp login'")
        || low.contains("run `amp login`")
}

/// Inspect the final process exit message and captured stderr tail so stderr-only
/// authentication errors (e.g. invalid `AMP_API_KEY`) still emit `account.ampNotLoggedIn`.
fn is_amp_auth_exit(finish_msg: Option<&str>, stderr_tail: &[String]) -> bool {
    finish_msg.is_some_and(is_amp_login_prompt)
        || stderr_tail.iter().any(|l| is_amp_login_prompt(l))
}

pub async fn run(mut spec: StartSpec, em: Emitter, mut rx: mpsc::UnboundedReceiver<AdapterCmd>) {
    let mut carry_queue: Vec<Prompt> = Vec::new();
    let mut thread_id: Option<String> = spec
        .resume
        .as_deref()
        .map(str::trim)
        .filter(|s| super::history::is_valid_amp_thread_id(s))
        .map(str::to_string);
    let mut announced_ready = false;
    // Collect any pending memory/system notices upfront so resumed sessions with updated
    // `append_system_prompt` (`system_notice = true`) still receive them on the next turn.
    let mut pending_notices: Vec<String> = Vec::new();
    if let Some(m) = acp_memory_notice(&spec) {
        pending_notices.push(m);
    }
    if let Some(c) = acp_client_mcp_notice(&spec) {
        pending_notices.push(c);
    }
    if let Some(s) = acp_system_notice(&spec) {
        pending_notices.push(s);
    }

    loop {
        // Each spawned Amp process reports its own cumulative cost starting from 0.
        let mut last_cost: f64 = 0.0;
        spec.resume = thread_id.clone();
        let active_key = LaunchKey::from_spec(&spec, thread_id.is_some());
        let args = build_args(&spec);
        let mut p = match JsonProc::spawn_with_env(
            &spec.program,
            &args,
            &spec.cwd,
            &spec.env,
            &spec.env_unset,
        ) {
            Ok(p) => p,
            Err(e) => {
                return em.exited_coded(
                    ErrorDetail::new("process.spawnFailed")
                        .param("program", "amp")
                        .param("cause", e.to_string()),
                    format!("Failed to start amp: {e}"),
                );
            }
        };

        let mut st = AmpState {
            thread_id: thread_id.clone(),
            model: spec.model.clone(),
            queue: std::mem::take(&mut carry_queue),
            ..Default::default()
        };

        let mut killed = false;
        let mut restart_loop = false;
        let mut interrupted_turn = false;
        let mut pipe_broken = false;
        let mut fatal_auth: Option<(ErrorDetail, String)> = None;

        if !announced_ready {
            // Drain any already-enqueued commands (e.g. Hub::deliver_tracked already set Running
            // and pushed Send into `rx`) before deciding whether to report initial Idle.
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    AdapterCmd::Send(prompt) => st.queue.push(prompt),
                    AdapterCmd::SetModel(m) => {
                        let trimmed = m.trim();
                        spec.model = (!trimmed.is_empty()).then(|| trimmed.to_string());
                        st.model = spec.model.clone();
                        if !trimmed.is_empty() {
                            em.model(trimmed);
                        }
                    }
                    AdapterCmd::SetEffort(e) => {
                        let trimmed = e.trim();
                        spec.effort = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    }
                    AdapterCmd::SetPermissionMode(mode) => {
                        spec.permission_mode = mode;
                    }
                    AdapterCmd::Interrupt => {
                        st.queue.clear();
                    }
                    AdapterCmd::Kill => {
                        killed = true;
                        break;
                    }
                    AdapterCmd::SetModelConfig { .. }
                    | AdapterCmd::StopTask(_)
                    | AdapterCmd::Permission { .. }
                    | AdapterCmd::PtyInput(_)
                    | AdapterCmd::PtyResize { .. } => {}
                }
            }
            if !killed {
                let has_thread = thread_id.is_some() || st.thread_id.is_some();
                let next_key = LaunchKey::from_spec(&spec, has_thread);
                if active_key.differs(&next_key, has_thread) {
                    // Restart before announcing ready so the restarted process still emits Idle
                    // instead of leaving a prewarmed session stuck in Starting.
                    restart_loop = true;
                } else {
                    announced_ready = true;
                    if st.queue.is_empty() {
                        em.status(SessionStatus::Idle, None);
                    }
                }
            }
        }

        // Flush any prompt queued across a model/permission restart or initial startup batch.
        if !killed && !restart_loop && !st.queue.is_empty() {
            let next = st.queue.remove(0);
            if !send_prompt(&mut p, &mut st, &em, next, &mut pending_notices).await {
                pipe_broken = true;
            }
        }

        if !killed && !restart_loop && !pipe_broken {
            loop {
                tokio::select! {
                    line = p.stdout.next_line() => {
                        let Ok(Some(line)) = line else { break };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                            if is_amp_login_prompt(trimmed) {
                                fatal_auth = Some((
                                    ErrorDetail::new("account.ampNotLoggedIn"),
                                    "Amp is not signed in. Run amp login or configure AMP_API_KEY first."
                                        .to_string(),
                                ));
                                break;
                            }
                            continue;
                        };
                        handle_stream_line(&v, &mut st, &mut last_cost, &em);
                        if st.thread_id.is_some() {
                            thread_id = st.thread_id.clone();
                        }
                        if !st.in_turn {
                            if st.needs_restart {
                                st.needs_restart = false;
                                restart_loop = true;
                                break;
                            }
                            if !st.queue.is_empty() {
                                let next = st.queue.remove(0);
                                if !send_prompt(&mut p, &mut st, &em, next, &mut pending_notices).await {
                                    break;
                                }
                            }
                        }
                    }
                    cmd = rx.recv() => {
                        let Some(first_cmd) = cmd else {
                            killed = true;
                            break;
                        };
                        // Coalesce immediately-queued config updates (e.g. Hub::set_model emits
                        // SetModel followed immediately by SetEffort("")) to avoid double restarts,
                        // while checking launch config immediately after each mutation so a
                        // `[SetModel("new"), Send(p)]` batch queues `p` for the restarted process.
                        let mut batch = vec![first_cmd];
                        while let Ok(more) = rx.try_recv() {
                            batch.push(more);
                        }
                        for cmd in batch {
                            let mut config_mutated = false;
                            match cmd {
                                AdapterCmd::Send(prompt) => {
                                    if st.in_turn || restart_loop || st.needs_restart || !st.queue.is_empty() {
                                        st.queue.push(prompt);
                                    } else if !send_prompt(&mut p, &mut st, &em, prompt, &mut pending_notices).await {
                                        pipe_broken = true;
                                        break;
                                    }
                                }
                                AdapterCmd::SetModel(m) => {
                                    let trimmed = m.trim();
                                    spec.model = (!trimmed.is_empty()).then(|| trimmed.to_string());
                                    st.model = spec.model.clone();
                                    if !trimmed.is_empty() {
                                        em.model(trimmed);
                                    }
                                    config_mutated = true;
                                }
                                AdapterCmd::SetEffort(e) => {
                                    let trimmed = e.trim();
                                    spec.effort = (!trimmed.is_empty()).then(|| trimmed.to_string());
                                    config_mutated = true;
                                }
                                AdapterCmd::SetPermissionMode(mode) => {
                                    spec.permission_mode = mode;
                                    config_mutated = true;
                                }
                                AdapterCmd::Interrupt => {
                                    st.queue.clear();
                                    if st.in_turn {
                                        st.interrupting = true;
                                        st.in_turn = false;
                                        interrupted_turn = true;
                                        restart_loop = true;
                                    }
                                }
                                AdapterCmd::Kill => {
                                    killed = true;
                                }
                                AdapterCmd::SetModelConfig { .. }
                                | AdapterCmd::StopTask(_)
                                | AdapterCmd::Permission { .. }
                                | AdapterCmd::PtyInput(_)
                                | AdapterCmd::PtyResize { .. } => {}
                            }
                            if killed {
                                break;
                            }
                            if config_mutated {
                                let has_thread = thread_id.is_some() || st.thread_id.is_some();
                                let next_key = LaunchKey::from_spec(&spec, has_thread);
                                let differs = active_key.differs(&next_key, has_thread);
                                if st.in_turn {
                                    st.needs_restart = differs;
                                } else {
                                    restart_loop = interrupted_turn || differs;
                                }
                            }
                        }
                        if killed || restart_loop || pipe_broken {
                            break;
                        }
                        // If a same-batch config change queued a Send and a later command reverted
                        // the config back to `active_key`, flush the queued prompt immediately.
                        if !st.in_turn && !st.queue.is_empty() {
                            let next = st.queue.remove(0);
                            if !send_prompt(&mut p, &mut st, &em, next, &mut pending_notices).await {
                                break;
                            }
                        }
                    }
                }
            }
        }

        if st.thread_id.is_some() {
            thread_id = st.thread_id.clone();
        }
        carry_queue = st.queue;
        let stderr_tail = p.stderr_tail_snapshot();
        // Always wait for the old process tree to exit BEFORE emitting TurnEnd on Interrupt,
        // preventing concurrent git checkpoints or `threads continue` collisions.
        let finish_msg = p.finish(killed || restart_loop || fatal_auth.is_some()).await;
        if fatal_auth.is_none()
            && !killed
            && !restart_loop
            && is_amp_auth_exit(finish_msg.as_deref(), &stderr_tail)
        {
            fatal_auth = Some((
                ErrorDetail::new("account.ampNotLoggedIn"),
                "Amp is not signed in. Run amp login or configure AMP_API_KEY first.".to_string(),
            ));
        }

        if interrupted_turn {
            em.event(EventBody::TurnEnd {
                stop_reason: Some("interrupted".into()),
                model: st.reported_model.clone().or_else(|| st.model.clone()),
            });
        }

        if killed {
            return em.exited(None);
        }
        if restart_loop {
            continue;
        }
        if st.in_turn {
            em.event(EventBody::TurnEnd {
                stop_reason: Some("error".into()),
                model: st.reported_model.clone().or_else(|| st.model.clone()),
            });
        }
        if let Some((detail, msg)) = fatal_auth {
            return em.exited_coded(detail, msg);
        }
        return em.exited(finish_msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn make_spec() -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin("amp")),
            tool: AgentId::builtin("amp").legacy_tool_fallback(),
            mode: SessionMode::Structured,
            program: PathBuf::from("amp"),
            cwd: PathBuf::from("/tmp"),
            resume: None,
            replay: false,
            replay_skip: 0,
            session_id: None,
            fork_session: false,
            fork_fallback_handoff: None,
            model: Some("openai/gpt-5.4".into()),
            effort: Some("high".into()),
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            extra_args: vec![],
            env: BTreeMap::new(),
            env_unset: vec![],
            account_id: None,
            account_handoff: None,
            data_dir: None,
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
            auth_method: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: false,
            acp_bypass_args: vec![],
            acp_bypass_env: BTreeMap::new(),
            display_name: "Amp".into(),
            sample_process_tree: false,
        }
    }

    #[test]
    fn normalizes_amp_tool_names() {
        assert_eq!(normalize_tool_name("bash"), "Bash");
        assert_eq!(normalize_tool_name("read_file"), "Read");
        assert_eq!(normalize_tool_name("edit_file"), "Update");
        assert_eq!(normalize_tool_name("create_file"), "Write");
        assert_eq!(normalize_tool_name("grep"), "Grep");
        assert_eq!(normalize_tool_name("glob"), "Glob");
        assert_eq!(normalize_tool_name("read_web_page"), "WebFetch");
        assert_eq!(normalize_tool_name("oracle"), "Agent");
        assert_eq!(normalize_tool_name("custom_mcp"), "custom_mcp");
    }

    #[test]
    fn build_args_omits_effort_on_continue_and_uses_native_dangerously_allow_all() {
        let mut spec = make_spec();
        // New thread with explicit provider/model gets --effort.
        let new_args = build_args(&spec);
        assert!(new_args.contains(&"--no-archive-after-execute".to_string()));
        assert!(new_args.windows(2).any(|w| w == ["--model", "openai/gpt-5.4"]));
        assert!(new_args.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(!new_args.contains(&"--dangerously-allow-all".to_string()));

        // Continuing an existing thread MUST omit `--effort` (Amp rejects it) and include bypass flag.
        spec.resume = Some("T-abc123".into());
        spec.permission_mode = "bypass".into();
        let cont_args = build_args(&spec);
        assert_eq!(&cont_args[0..3], &["threads", "continue", "T-abc123"]);
        assert!(cont_args.windows(2).any(|w| w == ["--model", "openai/gpt-5.4"]));
        assert!(!cont_args.contains(&"--effort".to_string()));
        assert!(cont_args.contains(&"--dangerously-allow-all".to_string()));

        // Leading-dash malicious resume ID must be rejected from CLI arguments.
        spec.resume = Some("--mcp-config=evil".into());
        let bad_args = build_args(&spec);
        assert!(!bad_args.iter().any(|x| x.contains("evil")));

        // Named mode uses `--mode` and omits `--effort`.
        spec.resume = None;
        spec.model = Some("ultra".into());
        let mode_args = build_args(&spec);
        assert!(mode_args.windows(2).any(|w| w == ["--mode", "ultra"]));
        assert!(!mode_args.contains(&"--effort".to_string()));
    }

    #[test]
    fn usage_delta_deduplicates_assistant_snapshots() {
        let first = Usage {
            input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        };
        let d1 = usage_delta(None, &first).unwrap();
        assert_eq!(d1.input_tokens, 100);
        assert_eq!(d1.output_tokens, 20);
        // Duplicate snapshot emits nothing.
        assert!(usage_delta(Some(&first), &first).is_none());
        // Incremental update emits only positive delta.
        let second = Usage {
            input_tokens: 100,
            output_tokens: 55,
            ..Default::default()
        };
        let d2 = usage_delta(Some(&first), &second).unwrap();
        assert_eq!(d2.input_tokens, 0);
        assert_eq!(d2.output_tokens, 35);
    }

    #[test]
    fn launch_key_ignores_effort_after_thread_id_acquired() {
        let mut spec = make_spec();
        spec.model = Some("openai/gpt-5.4".into());
        spec.effort = Some("high".into());
        let active_key = LaunchKey::from_spec(&spec, false);
        assert_eq!(active_key.effort.as_deref(), Some("high"));

        // Once Turn 1 yields a thread_id, computing next_key with has_thread=true drops effort,
        // so `differs(..., true)` must return false and never trigger a spurious restart.
        let next_key = LaunchKey::from_spec(&spec, true);
        assert_eq!(next_key.effort, None);
        assert!(!active_key.differs(&next_key, true));

        // Changing model still triggers restart even when has_thread=true.
        spec.model = Some("anthropic/claude-opus-4-6".into());
        let changed_model = LaunchKey::from_spec(&spec, true);
        assert!(active_key.differs(&changed_model, true));
    }

    #[test]
    fn detects_amp_interactive_login_prompt_lines() {
        assert!(is_amp_login_prompt("No API key found. Starting login flow..."));
        assert!(is_amp_login_prompt("Waiting for confirmation in the browser..."));
        assert!(is_amp_login_prompt("Error: Invalid or missing API key. Run 'amp login' to authenticate."));
        assert!(!is_amp_login_prompt("{\"type\":\"system\",\"subtype\":\"init\"}"));
        assert!(!is_amp_login_prompt("Warning: plugin cache refreshed"));

        // Stderr-only invalid AMP_API_KEY exits must also be classified as auth failures.
        assert!(is_amp_auth_exit(
            Some("Process exited (exit status: 1)\nError: Invalid or missing API key. Run 'amp login' to authenticate."),
            &[],
        ));
        assert!(is_amp_auth_exit(
            None,
            &["Error: Invalid or missing API key. Run 'amp login' to authenticate.".to_string()],
        ));
        assert!(!is_amp_auth_exit(
            Some("Process exited (exit status: 1)\nnetwork timeout"),
            &["network timeout".to_string()],
        ));
    }

    #[test]
    fn assistant_terminal_stop_reason_ends_turn_without_duplicate_on_trailing_result() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = AmpState {
            in_turn: true,
            ..Default::default()
        };
        let mut last_cost = 0.0;

        // 1. Tool-use assistant frame keeps the turn active.
        handle_stream_line(
            &json!({
                "type": "assistant",
                "parent_tool_use_id": null,
                "session_id": "T-amp-1",
                "message": {
                    "role": "assistant",
                    "stop_reason": "tool_use",
                    "content": [{"type": "tool_use", "id": "call-1", "name": "bash", "input": {"cmd": "echo hi"}}],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }
            }),
            &mut st,
            &mut last_cost,
            &em,
        );
        assert!(st.in_turn, "tool_use must not end the turn");

        // 2. Subagent assistant frame with end_turn must not end the top-level turn.
        handle_stream_line(
            &json!({
                "type": "assistant",
                "parent_tool_use_id": "call-1",
                "session_id": "T-amp-1",
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "subagent done"}]
                }
            }),
            &mut st,
            &mut last_cost,
            &em,
        );
        assert!(st.in_turn, "subagent end_turn must not end the top-level turn");

        // 3. Top-level assistant frame with end_turn completes the turn immediately.
        handle_stream_line(
            &json!({
                "type": "assistant",
                "parent_tool_use_id": null,
                "session_id": "T-amp-1",
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "OK"}],
                    "usage": {"input_tokens": 12, "output_tokens": 3}
                }
            }),
            &mut st,
            &mut last_cost,
            &em,
        );
        assert!(!st.in_turn, "top-level end_turn must finish the turn");

        // 4. Trailing EOF `result` frame must neither double-emit TurnEnd nor double-count tokens.
        handle_stream_line(
            &json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "session_id": "T-amp-1",
                "usage": {"input_tokens": 22, "output_tokens": 8}
            }),
            &mut st,
            &mut last_cost,
            &em,
        );
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        let turn_ends = evs
            .iter()
            .filter(|e| matches!(e.body, EventBody::TurnEnd { .. }))
            .count();
        let total_in: u64 = evs
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::Usage { usage } => Some(usage.input_tokens),
                _ => None,
            })
            .sum();
        assert_eq!(turn_ends, 1, "trailing result must not emit a second TurnEnd");
        assert_eq!(total_in, 22, "trailing result must not double-count usage tokens");
    }
}
