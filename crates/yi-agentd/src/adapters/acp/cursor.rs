use super::dialect::AcpDialect;
use super::{flush_plain, is_compact_command, meta_error, new_session, Pending, Seg, State};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::collections::HashMap;
use yi_proto::*;

/// Per-process Cursor state owned exclusively by `CursorDialect`.
#[derive(Default)]
pub(super) struct CursorState {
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
    /// Cursor's `cursor/ask_question` requests: request id -> JSON-RPC id
    pub(super) asks: HashMap<String, Value>,
    pub(super) compact: Option<CursorCompact>,
}

pub(super) fn config_pending(cs: &CursorState, st: &State) -> bool {
    !cs.config_queue.is_empty()
        || st.queued_model.is_some()
        || st
            .pending
            .values()
            .any(|p| matches!(p, Pending::SetModel | Pending::SetConfig | Pending::SetEffort))
}

/// `grok-4.7[context=256k]` (the old single-string form) -> `grok-4.7`
pub(super) fn base_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

/// Before a prompt: a model switch that failed is sent again with the chosen parameters.
pub(super) fn retry_failed_model(cs: &mut CursorState) -> bool {
    let Some(model) = cs.model_failed.take() else {
        return false;
    };
    cs.model_retried = false;
    cs.config_queue.insert(0, ("model".into(), model));
    let wanted = cs.wanted.clone();
    cs.config_queue.extend(wanted);
    true
}

pub(super) fn next_config(cs: &mut CursorState, st: &mut State) -> Option<Value> {
    if st.loading
        || st.session_id.is_none()
        || !cs.parameterized
        || st
            .pending
            .values()
            .any(|p| matches!(p, Pending::SetModel | Pending::SetConfig))
    {
        return None;
    }
    while !cs.config_queue.is_empty() {
        let (mut id, value) = cs.config_queue.remove(0);
        // The old model string used `reasoning_effort` for every model; Cursor now names it per model
        if id != "model"
            && !cs.config_options.iter().any(|o| o.id == id)
            && matches!(id.as_str(), "reasoning" | "reasoning_effort" | "effort")
        {
            if let Some(o) = cs
                .config_options
                .iter()
                .find(|o| o.category == "thought_level")
            {
                id = o.id.clone();
            }
        }
        // Saved parameters may no longer exist after a model switch or tool upgrade.
        if id != "model"
            && !cs
                .config_options
                .iter()
                .any(|o| o.id == id && o.options.iter().any(|v| v.value == value))
        {
            continue;
        }
        cs.config_inflight = Some((id.clone(), value.clone()));
        return Some(st.req(
            Pending::SetConfig,
            "session/set_config_option",
            json!({"sessionId":st.session_id,"configId":id,"value":value}),
        ));
    }
    None
}

/// The current model and its adjustable parameters in a `configOptions` list.
pub(crate) fn config_params(r: &Value) -> Option<(Option<String>, Vec<ModelConfigOption>)> {
    let options = r["configOptions"].as_array()?;
    let model = options
        .iter()
        .find(|o| o["id"] == "model")
        .and_then(|o| o["currentValue"].as_str())
        .map(str::to_string);
    let params = options
        .iter()
        .filter(|o| matches!(o["category"].as_str(), Some("model_config" | "thought_level")))
        .filter_map(|o| serde_json::from_value::<ModelConfigOption>(o.clone()).ok())
        .collect();
    Some((model, params))
}

/// Track Cursor's config state. Only the answer to `session/set_config_option` is published: Cursor's `session/new`
/// lists `mode` and `model` but not the model's parameters, which would read as "this model has none".
pub(super) fn apply_config_options(cs: &mut CursorState, r: &Value) {
    let Some((model, params)) = config_params(r) else {
        return;
    };
    if model.is_some() {
        cs.config_model = model;
    }
    cs.config_options = params;
}

pub(super) fn publish_config(cs: &CursorState, em: &Emitter) {
    if let Some(model) = &cs.config_model {
        em.model_config_confirmed(model, cs.config_options.clone());
    }
}

/// Cursor's emulated `/compact` in progress.
#[derive(Default)]
pub(super) struct CursorCompact {
    pub(super) started: i64,
    /// The summary Cursor is writing (kept out of the chat)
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

/// A `/compact` message, possibly behind context the hub put first (`<yi-…>…</yi-…>` blocks):
/// returns that context and the user's extra instructions.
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
    is_compact_command(t)
        .then(|| (prior.join("\n\n"), t.trim()["/compact".len()..].trim().to_string()))
}

pub(super) fn cursor_compact_start(
    cs: &mut CursorState,
    st: &mut State,
    em: &Emitter,
    prior: &str,
    extra: String,
) -> Value {
    let now = now_ms();
    st.compacting = Some(now);
    cs.compact = Some(CursorCompact {
        started: now,
        ..Default::default()
    });
    em.event(EventBody::Compact {
        phase: "start".into(),
        trigger: Some("manual".into()),
        pre_tokens: None,
        post_tokens: None,
        duration_ms: None,
    });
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
    st.req(
        Pending::Prompt,
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":text}]}),
    )
}

pub(super) fn cursor_compact_summarized(
    cs: &mut CursorState,
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    r: &Value,
) -> Vec<Value> {
    let stop = r["stopReason"].as_str().unwrap_or("end_turn").to_string();
    if let Some(msg) = meta_error(r) {
        let hint = CursorDialect::new().format_auth_error(st, spec, &msg);
        cursor_compact_fail(cs, st, em, Some((hint, None)), "error");
        return vec![];
    }
    if stop == "cancelled" {
        cursor_compact_fail(cs, st, em, None, "cancelled");
        return vec![];
    }
    let saved: Vec<(String, String)> = cs
        .config_options
        .iter()
        .filter(|o| !o.current_value.is_empty())
        .map(|o| (o.id.clone(), o.current_value.clone()))
        .collect();
    let Some(c) = cs.compact.as_mut() else {
        return vec![];
    };
    c.summary = c.summary.trim().to_string();
    if c.summary.is_empty() {
        cursor_compact_fail(
            cs,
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
    if cs.parameterized {
        st.want_model = cs.config_model.clone();
    }
    cs.spec_params_stale = true;
    st.resumed = false;
    vec![new_session(st, spec, spec.mcp_servers.clone())]
}

pub(super) fn cursor_compact_done(st: &mut State, spec: &StartSpec, em: &Emitter, c: CursorCompact) {
    st.compacting = None;
    st.prompting = false;
    st.system_notice = crate::adapters::acp_system_reminder(spec);
    if st.memory_enabled {
        st.memory_notice = em
            .memory_prompt_snapshot()
            .map(|p| format!("<system-reminder>\n{p}\n</system-reminder>"))
            .or_else(|| crate::adapters::acp_memory_reminder(spec));
    }
    st.desktop_notice = spec
        .mcp_servers
        .iter()
        .any(|server| server["name"] == crate::mcp::DESKTOP_SERVER);
    st.browser_notice = spec
        .mcp_servers
        .iter()
        .any(|server| server["name"] == crate::mcp::BROWSER_SERVER);
    em.pending_context(format!(
        "<yi-compact-summary>\n{CURSOR_COMPACT_INTRO}\n\n{}\n</yi-compact-summary>",
        c.summary
    ));
    em.context(0.0);
    let duration = u64::try_from(now_ms() - c.started).ok();
    em.event(EventBody::Compact {
        phase: "done".into(),
        trigger: Some("manual".into()),
        pre_tokens: None,
        post_tokens: None,
        duration_ms: duration,
    });
    em.event(EventBody::TurnEnd {
        stop_reason: Some("end_turn".into()),
        model: None,
    });
}

pub(super) fn cursor_compact_fail(
    cs: &mut CursorState,
    st: &mut State,
    em: &Emitter,
    msg: Option<(String, Option<ErrorDetail>)>,
    stop: &str,
) {
    let started = cs.compact.take().map(|c| c.started).unwrap_or_else(now_ms);
    st.compacting = None;
    st.prompting = false;
    st.want_model = None;
    if let Some((message, detail)) = msg {
        em.event(EventBody::Error { message, detail });
    }
    let duration = u64::try_from(now_ms() - started).ok();
    em.event(EventBody::Compact {
        phase: "failed".into(),
        trigger: Some("manual".into()),
        pre_tokens: None,
        post_tokens: None,
        duration_ms: duration,
    });
    em.event(EventBody::TurnEnd {
        stop_reason: Some(stop.to_string()),
        model: None,
    });
}

/// Cursor's ACP doesn't report token usage, so the context ratio is read from its local SQLite store.
pub(super) fn cursor_context(sid: &str) -> Option<f64> {
    cursor_context_in(&crate::paths::home().join(".cursor"), sid)
}

pub(super) fn cursor_context_in(root: &std::path::Path, sid: &str) -> Option<f64> {
    let acp = root.join("acp-sessions").join(sid).join("store.db");
    let db = if acp.is_file() {
        acp
    } else {
        std::fs::read_dir(root.join("chats"))
            .ok()?
            .flatten()
            .map(|d| d.path().join(sid).join("store.db"))
            .find(|p| p.is_file())?
    };
    let conn =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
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

pub(super) fn pb_walk<'a>(
    b: &'a [u8],
    mut f: impl FnMut(u64, u64, u64, &'a [u8]) -> bool,
) -> Option<()> {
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
    pb_walk(b, |n, wt, _, s| (n == no && wt == 2).then(|| out = Some(s)).is_some())?;
    out
}

pub(super) fn pb_varint(b: &[u8], no: u64) -> Option<u64> {
    let mut out = None;
    pb_walk(b, |n, wt, v, _| (n == no && wt == 0).then(|| out = Some(v)).is_some())?;
    out
}

/// Cursor (`cursor-agent acp`) ACP dialect owning all Cursor-specific state.
pub struct CursorDialect {
    pub(super) state: CursorState,
    pending_compact_done: Option<CursorCompact>,
}

impl Default for CursorDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorDialect {
    pub fn new() -> Self {
        Self {
            state: CursorState {
                enabled: true,
                ..Default::default()
            },
            pending_compact_done: None,
        }
    }
}

impl super::dialect::AcpDialect for CursorDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "cursor"
    }

    fn init_state(&mut self, _st: &mut State, _spec: &StartSpec) {
        self.state.enabled = true;
    }

    fn client_capabilities(&self) -> Value {
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "_meta": {"parameterizedModelPicker": true}
        })
    }

    fn startup_timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(60))
    }

    fn on_startup_timeout(
        &self,
        _st: &State,
        _spec: &StartSpec,
        _stderr: &[String],
        _env: &std::collections::BTreeMap<String, String>,
        _display_name: &str,
    ) -> (String, Option<ErrorDetail>) {
        (
            "Cursor did not create a session within 60 seconds. Check your account sign-in and network, then try again.".into(),
            Some(ErrorDetail::new("account.cursorStartupTimeout")),
        )
    }

    fn can_start_prompt(&self, st: &State) -> bool {
        !config_pending(&self.state, st)
    }

    fn can_enqueue_steer(&self, st: &State) -> bool {
        !config_pending(&self.state, st)
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        next_config(&mut self.state, st).into_iter().collect()
    }

    fn on_before_send(&mut self, st: &mut State) -> Vec<Value> {
        if retry_failed_model(&mut self.state) {
            next_config(&mut self.state, st).into_iter().collect()
        } else {
            vec![]
        }
    }

    fn on_prepare_prompt(
        &mut self,
        st: &mut State,
        em: &Emitter,
        p: &crate::adapters::Prompt,
        _brain_dir_override: Option<&std::path::Path>,
    ) -> Option<Value> {
        if self.state.enabled {
            if let Some((prior, extra)) = split_compact(&p.text) {
                return Some(cursor_compact_start(&mut self.state, st, em, &prior, extra));
            }
        }
        None
    }

    fn handle_set_model(&mut self, st: &mut State, model: String) -> Option<Value> {
        self.state.wanted.clear();
        self.state.config_queue.clear();
        self.state.model_failed = None;
        self.state.model_retried = false;
        if st.session_id.is_some() {
            if self.state.parameterized {
                self.state
                    .config_queue
                    .push(("model".into(), base_model(&model).into()));
                next_config(&mut self.state, st)
            } else {
                super::request_model_with_dialect(st, self, model)
            }
        } else {
            st.want_model = Some(model);
            self.state.spec_params_stale = true;
            None
        }
    }

    fn on_set_model_config(&mut self, st: &mut State, id: String, value: String) -> Option<Value> {
        self.state.wanted.retain(|(k, _)| *k != id);
        self.state.wanted.push((id.clone(), value.clone()));
        self.state.config_queue.push((id, value));
        next_config(&mut self.state, st)
    }

    fn has_open_interactions(&self) -> bool {
        !self.state.asks.is_empty()
    }

    fn drain_custom_interactions(&mut self) -> Vec<(String, Value)> {
        self.state.asks.drain().collect()
    }

    fn has_custom_interaction(&self, request_id: &str) -> bool {
        self.state.asks.contains_key(request_id)
    }

    fn resolve_custom_interaction(
        &mut self,
        request_id: &str,
        option_id: &str,
        answers: &[QuestionAnswer],
        em: &Emitter,
    ) -> Option<Value> {
        let rpc_id = self.state.asks.remove(request_id)?;
        let outcome = match option_id {
            QUESTION_ANSWER => json!({"outcome":"answered","answers":answers.iter()
                .filter(|a| !a.selected.is_empty())
                .map(|a| json!({"questionId":a.question_id,"selectedOptionIds":a.selected}))
                .collect::<Vec<_>>()}),
            "cancelled" => json!({"outcome":"cancelled"}),
            _ => json!({"outcome":"skipped","reason":"User skipped questions"}),
        };
        em.event(EventBody::PermissionResolved {
            request_id: request_id.to_string(),
            option_id: option_id.to_string(),
            answers: answers.to_vec(),
        });
        Some(json!({"jsonrpc":"2.0","id":rpc_id,"result":{"outcome":outcome}}))
    }

    fn on_chunk_pre(&mut self, _st: &State, seg: Seg, text: &str) -> bool {
        if let Some(c) = self.state.compact.as_mut().filter(|c| !c.replacing) {
            if seg == Seg::Agent {
                c.summary.push_str(text);
            }
            return false;
        }
        true
    }

    fn on_error_intercept(
        &mut self,
        st: &mut State,
        em: &Emitter,
        kind: Pending,
        msg: &str,
    ) -> bool {
        if self.state.compact.is_some() && matches!(kind, Pending::Prompt | Pending::Session) {
            let pair = if kind == Pending::Session {
                (
                    format!("Creating the new session for compaction failed: {msg}"),
                    Some(ErrorDetail::new("compact.newSessionFailed").param("cause", msg)),
                )
            } else {
                (msg.to_string(), None)
            };
            cursor_compact_fail(&mut self.state, st, em, Some(pair), "error");
            return true;
        }
        false
    }

    fn on_set_config_error(&mut self, _st: &mut State, em: &Emitter, msg: &str) {
        let (id, value) = self.state.config_inflight.take().unwrap_or_default();
        if id == "model" {
            if self.state.config_queue.iter().any(|(k, _)| k == "model") {
                self.state.model_retried = false;
                return;
            }
            if !self.state.model_retried {
                self.state.model_retried = true;
                self.state.config_queue.insert(0, (id, value));
                return;
            }
            self.state.model_retried = false;
            self.state.config_queue.retain(|(k, _)| k == "model");
            match self.state.config_model.clone().filter(|c| *c != value) {
                Some(current) => {
                    self.state.config_queue.clear();
                    self.state.wanted.clear();
                    let (message, detail) = if em.model_config_restored(
                        &value,
                        &current,
                        self.state.config_options.clone(),
                    ) {
                        (
                            format!("Could not switch models, still on {current} (a model that just appeared after a refresh may need the process stopped and a new message sent): {msg}"),
                            ErrorDetail::new("model.switchFailedStillOn")
                                .param("current", current)
                                .param("cause", msg),
                        )
                    } else {
                        (
                            format!("Failed to switch model: {msg}"),
                            ErrorDetail::new("model.switchFailed").param("cause", msg),
                        )
                    };
                    em.event(EventBody::error_coded(detail, message));
                }
                None => {
                    em.model_config_settled();
                    self.state.model_failed = Some(value);
                    em.event(EventBody::error_coded(
                        ErrorDetail::new("model.switchRetryNext").param("cause", msg),
                        format!("Could not switch models; it will be tried again with the next message: {msg}"),
                    ));
                }
            }
        } else {
            self.state.wanted.retain(|(k, _)| *k != id);
            let actual = self
                .state
                .config_options
                .iter()
                .find(|o| o.id == id)
                .map(|o| o.current_value.clone())
                .unwrap_or_default();
            em.model_config_value(&id, &actual);
            em.event(EventBody::error_coded(
                ErrorDetail::new("model.paramSwitchFailed").param("cause", msg),
                format!("Could not change model parameter: {msg}"),
            ));
        }
    }

    fn on_session_result_begin(&mut self, _st: &mut State, kind: Pending) {
        self.pending_compact_done = match &self.state.compact {
            Some(c) if c.replacing && kind == Pending::Session => self.state.compact.take(),
            _ => None,
        };
        if let Some(c) = &self.pending_compact_done {
            self.state.config_queue = c.saved.clone();
            self.state.wanted = c.saved.clone();
        }
    }

    fn on_session_result_finish(&mut self, st: &mut State, spec: &StartSpec, em: &Emitter) -> bool {
        if let Some(c) = self.pending_compact_done.take() {
            cursor_compact_done(st, spec, em, c);
            return true;
        }
        false
    }

    fn on_prompt_result_intercept(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        r: &Value,
    ) -> Option<Vec<Value>> {
        if self.state.compact.is_some() {
            return Some(cursor_compact_summarized(&mut self.state, st, spec, em, r));
        }
        None
    }

    fn on_set_config_result(&mut self, _st: &mut State, em: &Emitter, r: &Value) {
        if self
            .state
            .config_inflight
            .take()
            .is_some_and(|(id, _)| id == "model")
        {
            self.state.model_retried = false;
        }
        apply_config_options(&mut self.state, r);
        publish_config(&self.state, em);
    }

    fn on_custom_request(
        &mut self,
        st: &mut State,
        _spec: &StartSpec,
        em: &Emitter,
        id: &Value,
        method: &str,
        params: &Value,
    ) -> Option<Vec<Value>> {
        if method != "cursor/ask_question" {
            return None;
        }
        flush_plain(st, em);
        let rid = id.to_string();
        let questions: Vec<Question> = params["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|q| Question {
                id: q["id"].as_str().unwrap_or("").to_string(),
                header: String::new(),
                question: q["prompt"].as_str().unwrap_or("").to_string(),
                options: q["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| QuestionOption {
                        id: o["id"].as_str().unwrap_or("").to_string(),
                        label: o["label"].as_str().unwrap_or("").to_string(),
                        description: String::new(),
                        label_key: None,
                    })
                    .collect(),
                multi_select: q["allowMultiple"].as_bool().unwrap_or(false),
                allow_other: false,
                secret: false,
            })
            .collect();
        self.state.asks.insert(rid.clone(), id.clone());
        let (title, title_detail) = match params["title"].as_str().filter(|t| !t.is_empty()) {
            Some(t) => (t.to_string(), None),
            None => (
                "Cursor has a question for you".to_string(),
                Some(ErrorDetail::new("question.promptTitle").param("name", "Cursor")),
            ),
        };
        em.event(EventBody::PermissionRequest {
            request_id: rid,
            tool_name: "ask_question".into(),
            title,
            title_detail,
            input: params.clone(),
            options: crate::adapters::question_options(),
            questions,
        });
        Some(vec![])
    }

    fn on_config_option_update(&mut self, _st: &mut State, _em: &Emitter, u: &Value) {
        if self.state.parameterized {
            apply_config_options(&mut self.state, u);
        }
    }

    fn login_command(&self) -> &'static str {
        "cursor-agent login"
    }

    fn allow_auto_authenticate_on_error(&self, _spec: &StartSpec) -> bool {
        false
    }

    fn read_context_usage(&self, st: &State) -> Option<f64> {
        st.session_id.as_deref().and_then(cursor_context)
    }

    fn on_session_models(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        r: &Value,
        _is_new: bool,
        out: &mut Vec<Value>,
    ) {
        let models = super::parse_models(r);
        self.state.parameterized = r["configOptions"].is_array();
        if self.state.parameterized {
            apply_config_options(&mut self.state, r);
        } else {
            em.model_config_settled();
        }
        let current = r["models"]["currentModelId"].as_str().map(str::to_string);
        let queued_config = std::mem::take(&mut self.state.config_queue);
        let want = st
            .want_model
            .take()
            .or_else(|| spec.model.clone())
            .map(|m| {
                if self.state.parameterized {
                    base_model(&m).to_string()
                } else {
                    m
                }
            })
            .filter(|m| !m.is_empty());
        let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
        if self.state.parameterized {
            let use_spec =
                !self.state.spec_params_stale && want.as_deref().is_some_and(|w| listed(w));
            let target = match (&want, &current) {
                (Some(w), _) if listed(w) => Some(w.clone()),
                (Some(w), Some(c)) => {
                    em.event(EventBody::error_coded(
                        ErrorDetail::new("model.cursorMissingFallback")
                            .param("wanted", w.clone())
                            .param("current", c.clone()),
                        format!("Cursor has no model {w}; using {c}"),
                    ));
                    em.model(c);
                    Some(c.clone())
                }
                (None, Some(c)) => {
                    em.model(c);
                    Some(c.clone())
                }
                _ => None,
            };
            match target {
                Some(t) => self.state.config_queue.insert(0, ("model".into(), t)),
                None => em.model_config_settled(),
            }
            if use_spec {
                if let Some(params) = spec
                    .model
                    .as_deref()
                    .and_then(|m| m.split_once('['))
                    .map(|(_, p)| p.trim_end_matches(']'))
                {
                    for param in params.split(',') {
                        if let Some((id, value)) = param.split_once('=') {
                            self.state
                                .wanted
                                .push((id.trim().into(), value.trim().into()));
                        }
                    }
                }
                for o in spec
                    .model_config_options
                    .iter()
                    .filter(|o| !o.current_value.is_empty())
                {
                    self.state.wanted.retain(|(k, _)| *k != o.id);
                    self.state
                        .wanted
                        .push((o.id.clone(), o.current_value.clone()));
                }
                let wanted = self.state.wanted.clone();
                self.state.config_queue.extend(wanted);
            }
            self.state.config_queue.extend(queued_config);
            em.models(models);
        } else {
            let wanted = want.filter(|w| listed(w));
            em.models(models);
            st.model_current = current.clone();
            match (wanted, &current) {
                (Some(w), c) if c.as_deref() != Some(w.as_str()) => {
                    out.push(super::set_model_with_dialect(st, self, &w))
                }
                (_, Some(c)) => em.model(c),
                _ => {}
            }
            self.state.config_queue.extend(queued_config);
        }
    }

    fn on_model_switch_error(&mut self, _st: &mut State, em: &Emitter) {
        em.model_config_settled();
    }

    fn on_model_switch_done(&mut self, _st: &mut State, em: &Emitter, _model: &str, _r: &Value) {
        em.model_config_settled();
    }

    fn classify_skill_command(&self, raw_desc: &str) -> Option<&'static str> {
        crate::agents::cursor::cursor_skill_scope(raw_desc)
    }
}
