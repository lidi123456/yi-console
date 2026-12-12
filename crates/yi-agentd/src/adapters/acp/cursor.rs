use super::{login_hint, meta_error, new_session, Pending, State};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::collections::HashMap;
use yi_proto::*;

/// Per-process Cursor state isolated from other ACP providers.
#[derive(Default)]
pub(super) struct CursorState {
    /// Cursor has no compaction over ACP; /compact is emulated (`cursor_compact_start`). `compacting` holds the queue meanwhile
    pub(super) enabled: bool,
    /// Cursor's parameterized picker is negotiated per process. Config changes run in order before prompts.
    pub(super) parameterized: bool,
    pub(super) config_options: Vec<ModelConfigOption>,
    pub(super) config_model: Option<String>,
    pub(super) config_queue: Vec<(String, String)>,
    /// The `session/set_config_option` waiting for its answer
    pub(super) config_inflight: Option<(String, String)>,
    /// Parameters the user chose for the current model; sent again after a failed model switch
    pub(super) wanted: Vec<(String, String)>,
    /// A failed model switch was already retried once
    pub(super) model_retried: bool,
    /// The model switch failed twice; tried again before the next prompt
    pub(super) model_failed: Option<String>,
    /// The model was switched before the session existed, so the parameters saved at launch belong to the old one
    pub(super) spec_params_stale: bool,
    /// Cursor's cursor/ask_question requests: request id -> (JSON-RPC id)
    pub(super) asks: HashMap<String, Value>,
    pub(super) compact: Option<CursorCompact>,
}

pub(super) fn config_pending(st: &State) -> bool {
    !st.cursor.config_queue.is_empty() || st.queued_model.is_some()
        || st.pending.values().any(|p| matches!(p, Pending::SetModel | Pending::SetConfig | Pending::SetEffort))
}

/// `grok-4.7[context=256k]` (the old single-string form) -> `grok-4.7`
pub(super) fn base_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

/// Before a prompt: a model switch that failed is sent again with the chosen parameters
pub(super) fn retry_failed_model(st: &mut State) -> bool {
    let Some(model) = st.cursor.model_failed.take() else { return false };
    st.cursor.model_retried = false;
    st.cursor.config_queue.insert(0, ("model".into(), model));
    let wanted = st.cursor.wanted.clone();
    st.cursor.config_queue.extend(wanted);
    true
}

pub(super) fn next_config(st: &mut State) -> Option<Value> {
    if st.loading || st.session_id.is_none() || !st.cursor.parameterized || st.pending.values().any(|p| matches!(p, Pending::SetModel | Pending::SetConfig)) {
        return None;
    }
    while !st.cursor.config_queue.is_empty() {
        let (mut id, value) = st.cursor.config_queue.remove(0);
        // The old model string used `reasoning_effort` for every model; Cursor now names it per model
        if id != "model" && !st.cursor.config_options.iter().any(|o| o.id == id) && matches!(id.as_str(), "reasoning" | "reasoning_effort" | "effort") {
            if let Some(o) = st.cursor.config_options.iter().find(|o| o.category == "thought_level") { id = o.id.clone(); }
        }
        // Saved parameters may no longer exist after a model switch or tool upgrade.
        if id != "model" && !st.cursor.config_options.iter().any(|o| o.id == id && o.options.iter().any(|v| v.value == value)) { continue; }
        st.cursor.config_inflight = Some((id.clone(), value.clone()));
        return Some(st.req(Pending::SetConfig, "session/set_config_option",
            json!({"sessionId":st.session_id,"configId":id,"value":value})));
    }
    None
}

/// The current model and its adjustable parameters in a `configOptions` list
pub(crate) fn config_params(r: &Value) -> Option<(Option<String>, Vec<ModelConfigOption>)> {
    let options = r["configOptions"].as_array()?;
    let model = options.iter().find(|o| o["id"] == "model").and_then(|o| o["currentValue"].as_str()).map(str::to_string);
    let params = options.iter().filter(|o| matches!(o["category"].as_str(), Some("model_config" | "thought_level")))
        .filter_map(|o| serde_json::from_value::<ModelConfigOption>(o.clone()).ok()).collect();
    Some((model, params))
}

/// Track the tool's state. Only the answer to `session/set_config_option` is published: Cursor's `session/new`
/// lists `mode` and `model` but not the model's parameters, which would read as "this model has none"
pub(super) fn apply_config_options(st: &mut State, r: &Value) {
    let Some((model, params)) = config_params(r) else { return; };
    if model.is_some() { st.cursor.config_model = model; }
    st.cursor.config_options = params;
}

pub(super) fn publish_config(st: &State, em: &Emitter) {
    if let Some(model) = &st.cursor.config_model {
        em.model_config_confirmed(model, st.cursor.config_options.clone());
    }
}


/// Cursor's emulated /compact in progress
#[derive(Default)]
pub(super) struct CursorCompact {
    pub(super) started: i64,
    /// The summary the tool is writing (kept out of the chat)
    pub(super) summary: String,
    /// The summary is done and `session/new` is out
    pub(super) replacing: bool,
    /// The model's parameters, set again on the fresh session
    pub(super) saved: Vec<(String, String)>,
}

pub(super) const CURSOR_COMPACT_PROMPT: &str = "The user ran /compact to free up context. Write a summary of this whole conversation that will \
replace it: a fresh session will continue from your summary alone. Do not call any tools and do not continue the task. Cover the \
user's goals and explicit requests, decisions and constraints, files and code touched (paths and the key changes), commands run and \
their results, errors and how they were resolved, the current state, and pending next steps. Keep exact names, paths and values. \
Reply with the summary only.";

pub(super) const CURSOR_COMPACT_INTRO: &str = "The earlier conversation in this session was compacted. This summary of it replaces the \
history; continue from it without repeating completed work.";

/// `/compact` or `/compact <instructions>` as typed by the user
pub fn is_compact_command(text: &str) -> bool {
    let t = text.trim();
    t == "/compact" || t.strip_prefix("/compact").is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// A /compact message, possibly behind context the hub put first (`<yi-…>…</yi-…>` blocks):
/// returns that context and the user's extra instructions
pub(super) fn split_compact(text: &str) -> Option<(String, String)> {
    let mut t = text.trim_start();
    let mut prior = vec![];
    while t.starts_with("<yi-") {
        let name = &t[1..t.find('>')?];
        let close = format!("</{name}>");
        let end = t.find(&close)? + close.len();
        prior.push(t[..end].to_string());
        t = t[end..].trim_start();
    }
    is_compact_command(t).then(|| (prior.join("\n\n"), t.trim()["/compact".len()..].trim().to_string()))
}

/// Cursor's ACP has no compaction (its terminal UI's /summarize isn't exposed), and it treats /compact as a plain prompt.
/// So the tool writes a summary (hidden), a fresh ACP session replaces the old one, and the hub puts the summary before
/// the next message. Messages sent meanwhile wait in the queue (`compacting`)
pub(super) fn cursor_compact_start(st: &mut State, em: &Emitter, prior: &str, extra: String) -> Value {
    let now = now_ms();
    st.compacting = Some(now);
    st.cursor.compact = Some(CursorCompact { started: now, ..Default::default() });
    em.event(EventBody::Compact { phase: "start".into(), trigger: Some("manual".into()), pre_tokens: None, post_tokens: None, duration_ms: None });
    let mut text = CURSOR_COMPACT_PROMPT.to_string();
    if !prior.is_empty() {
        text.push_str("\n\nContext carried over from before this session, to include in the summary:\n");
        text.push_str(prior);
    }
    if !extra.is_empty() {
        text.push_str("\n\nAdditional instructions from the user for the summary: ");
        text.push_str(&extra);
    }
    let sid = st.session_id.clone().unwrap_or_default();
    st.req(Pending::Prompt, "session/prompt", json!({"sessionId":sid,"prompt":[{"type":"text","text":text}]}))
}

/// The summary turn ended: open the fresh session, or give up and keep the old one
pub(super) fn cursor_compact_summarized(st: &mut State, spec: &StartSpec, em: &Emitter, r: &Value) -> Vec<Value> {
    let stop = r["stopReason"].as_str().unwrap_or("end_turn").to_string();
    if let Some(msg) = meta_error(r) {
        cursor_compact_fail(st, em, Some((login_hint(spec, &msg), None)), "error");
        return vec![];
    }
    if stop == "cancelled" {
        cursor_compact_fail(st, em, None, "cancelled");
        return vec![];
    }
    let saved: Vec<(String, String)> = st.cursor.config_options.iter()
        .filter(|o| !o.current_value.is_empty())
        .map(|o| (o.id.clone(), o.current_value.clone()))
        .collect();
    let Some(c) = st.cursor.compact.as_mut() else { return vec![] };
    c.summary = c.summary.trim().to_string();
    if c.summary.is_empty() {
        cursor_compact_fail(
            st,
            em,
            Some((
                "Compaction failed: Cursor returned no summary, the session is unchanged".into(),
                Some(ErrorDetail::new("compact.cursorEmptySummary")),
            )),
            &stop,
        );
        return vec![];
    }
    c.replacing = true;
    c.saved = saved;
    // Stay on the model in use, not the one the session was launched with
    if st.cursor.parameterized {
        st.want_model = st.cursor.config_model.clone();
    }
    st.cursor.spec_params_stale = true;
    st.resumed = false;
    vec![new_session(st, spec, em)]
}

/// The fresh session is up: the summary waits in the hub for the next message
pub(super) fn cursor_compact_done(st: &mut State, spec: &StartSpec, em: &Emitter, c: CursorCompact) {
    st.compacting = None;
    st.prompting = false;
    st.end_subagents();
    // A new tool session hasn't seen the appended system prompt, memory index, or the computer use notice
    st.system_notice = crate::adapters::acp_system_reminder(spec);
    if st.memory_enabled {
        st.memory_notice = em
            .memory_prompt_snapshot()
            .map(|p| format!("<system-reminder>\n{p}\n</system-reminder>"))
            .or_else(|| crate::adapters::acp_memory_reminder(spec));
    }
    st.desktop_notice = spec.mcp_servers.iter().any(|server| server["name"] == crate::mcp::DESKTOP_SERVER);
    st.browser_notice = spec.mcp_servers.iter().any(|server| server["name"] == crate::mcp::BROWSER_SERVER);
    em.pending_context(format!("<yi-compact-summary>\n{CURSOR_COMPACT_INTRO}\n\n{}\n</yi-compact-summary>", c.summary));
    em.context(0.0);
    let duration = u64::try_from(now_ms() - c.started).ok();
    em.event(EventBody::Compact { phase: "done".into(), trigger: Some("manual".into()), pre_tokens: None, post_tokens: None, duration_ms: duration });
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
}

pub(super) fn cursor_compact_fail(
    st: &mut State,
    em: &Emitter,
    msg: Option<(String, Option<ErrorDetail>)>,
    stop: &str,
) {
    let started = st.cursor.compact.take().map(|c| c.started).unwrap_or_else(now_ms);
    st.compacting = None;
    st.prompting = false;
    st.want_model = None;
    st.end_subagents();
    if let Some((message, detail)) = msg {
        em.event(EventBody::Error { message, detail });
    }
    let duration = u64::try_from(now_ms() - started).ok();
    em.event(EventBody::Compact { phase: "failed".into(), trigger: Some("manual".into()), pre_tokens: None, post_tokens: None, duration_ms: duration });
    em.event(EventBody::TurnEnd { stop_reason: Some(stop.to_string()), model: None });
}


/// Cursor's ACP doesn't report token usage, so the context ratio can only be read from its local session store:
/// `~/.cursor/acp-sessions/<sessionId>/store.db` (terminal fallback: `chats/<md5(cwd)>/<sessionId>/store.db`), whose meta table holds hex-encoded JSON;
/// its latestRootBlobId points to the root record in the blobs table (protobuf, unencrypted),
/// and field 5 of the root record is token_details { 1: used_tokens, 2: max_tokens }
pub(super) fn cursor_context(sid: &str) -> Option<f64> {
    cursor_context_in(&crate::paths::home().join(".cursor"), sid)
}

pub(super) fn cursor_context_in(root: &std::path::Path, sid: &str) -> Option<f64> {
    // ACP writes a separate copy. A terminal-mode copy can be absent or stale after switching back to chat.
    let acp = root.join("acp-sessions").join(sid).join("store.db");
    let db = if acp.is_file() { acp } else {
        std::fs::read_dir(root.join("chats")).ok()?.flatten()
            .map(|d| d.path().join(sid).join("store.db")).find(|p| p.is_file())?
    };
    let conn = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let meta: String = conn
        .query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))
        .ok()?;
    let meta: Value = serde_json::from_slice(&unhex(meta.trim())?).ok()?;
    let root = meta["latestRootBlobId"].as_str()?;
    let blob: Vec<u8> = conn
        .query_row("SELECT data FROM blobs WHERE id = ?1", [root], |r| r.get(0))
        .ok()?;
    let details = pb_field(&blob, 5)?;
    let used = pb_varint(details, 1)? as f64;
    let max = pb_varint(details, 2)? as f64;
    (max > 0.0).then(|| used / max * 100.0)
}

pub(super) fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

pub(super) fn read_varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut x = 0u64;
    for shift in (0..64).step_by(7) {
        let c = *b.get(*i)?;
        *i += 1;
        x |= u64::from(c & 0x7f) << shift;
        if c & 0x80 == 0 {
            return Some(x);
        }
    }
    None
}

/// Walk one level of protobuf, calling back for each field with (field number, wire type, varint value, length-delimited content)
pub(super) fn pb_walk<'a>(b: &'a [u8], mut f: impl FnMut(u64, u64, u64, &'a [u8]) -> bool) -> Option<()> {
    let mut i = 0;
    while i < b.len() {
        let tag = read_varint(b, &mut i)?;
        let (no, wt) = (tag >> 3, tag & 7);
        let (v, bytes): (u64, &[u8]) = match wt {
            0 => (read_varint(b, &mut i)?, &[]),
            1 => {
                i += 8;
                (0, &[])
            }
            2 => {
                let len = read_varint(b, &mut i)? as usize;
                let s = b.get(i..i.checked_add(len)?)?;
                i += len;
                (0, s)
            }
            5 => {
                i += 4;
                (0, &[])
            }
            _ => return None,
        };
        if f(no, wt, v, bytes) {
            return Some(());
        }
    }
    Some(())
}

pub(super) fn pb_field(b: &[u8], no: u64) -> Option<&[u8]> {
    let mut out = None;
    pb_walk(b, |n, wt, _, s| {
        (n == no && wt == 2).then(|| out = Some(s)).is_some()
    })?;
    out
}

pub(super) fn pb_varint(b: &[u8], no: u64) -> Option<u64> {
    let mut out = None;
    pb_walk(b, |n, wt, v, _| (n == no && wt == 0).then(|| out = Some(v)).is_some())?;
    out
}

