use super::antigravity::{
    agy_bg_meta, agy_brain_dir, agy_detached_permission, agy_detached_update,
    agy_model_supports_effort, agy_needs_watch_after_prompt, agy_recipient, agy_step_usage,
    agy_task_desc, agy_wake_end, antigravity_command_text, antigravity_limit, antigravity_models,
    count_agy_transcript_steps, current_agy_tasks, is_agy_bg_tool, is_agy_subagent_tool,
    mark_agy_prompt_error, mark_watch_settled, parse_agy_bg_task, poll_agy_prompt_bg,
    read_thought_level, record_agy_prompt_end, remember_agy_wake_progress,
    settle_agy_compactions, settle_agy_prompt_bg, step_agy_watch, AgyBgTask, AgyPendingCall,
    AgyStep, AgyWatch,
};
use super::cursor::{
    apply_config_options, base_model, config_params, cursor_compact_done, cursor_compact_fail,
    cursor_compact_summarized, cursor_context, publish_config,
};
use super::elicitation::{elicit_title, parse_elicitation, PendingElicit};
use super::generic::{
    apply_generic_config_update, config_mode_option, config_model_option, generic_usage_update,
    handle_generic_effort_error, read_generic_effort, take_generic_prompt_usage,
};
use super::kiro::{
    compaction_status, kiro_discard_steers, kiro_handle_meta_steering, kiro_handle_session_update,
    kiro_lock_holder, kiro_mcp_identity, kiro_recover_uninjected_steers, parse_kiro_commands,
};
use super::opencode::{
    apply_opencode_config_update, handle_opencode_effort_error, opencode_config_model_id,
    opencode_config_modes, opencode_exit_suffix, opencode_usage_update, read_opencode_effort,
    seed_opencode_usage, take_opencode_prompt_usage,
};
use super::qoder::{
    qoder_context, qoder_orphan_touch, qoder_orphaned_prompt_settled, qoder_wake_touch,
    seed_codebuddy_usage, seed_qoder_usage, sync_codebuddy_usage, sync_qoder_usage,
    QoderOrphanGrace,
};
use super::{
    apply_mode, chunk, clean_diff_texts, content_text, fallback_to_new_session, flush, gateway_tool,
    is_auth_error, is_missing_session, load_session, login_hint_with, meta_error, meta_tool_name,
    new_or_load, parse_models, prompt_usage, raw_output_text, set_model, Pending, Seg, State,
};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::{json, Value};
use yi_proto::*;

/// Dispatches one parsed JSON-RPC frame from the ACP child process into response, request, or notification handlers.
pub(super) fn handle(st: &mut State, spec: &StartSpec, v: &Value, em: &Emitter) -> Result<Vec<Value>, String> {
    let method = v["method"].as_str();
    if method.is_none() {
        let Some(id) = v["id"].as_u64() else {
            return Ok(vec![]);
        };
        let kind = st.pending.remove(&id).unwrap_or(Pending::Other);
        if let Some(err) = v.get("error") {
            return handle_error(st, spec, em, id, kind, err);
        }
        return handle_result(st, spec, em, id, kind, &v["result"]);
    }

    let method = method.unwrap_or("");
    let params = &v["params"];
    if !v["id"].is_null() {
        return handle_request(st, spec, v, method, params, em);
    }

    handle_notification(st, spec, em, method, params);
    Ok(vec![])
}

/// Settle any turn-end work held across in-flight `Pending::Steer` RPCs (both success and error paths,
/// including when a Kiro steer was already removed from `st.kiro.steers` by `steering_injected` before
/// its JSON-RPC response arrived).
fn settle_post_turn_steers(st: &mut State, spec: &StartSpec, em: &Emitter, out: &mut Vec<Value>) {
    if st.prompting {
        return;
    }
    if !st.steers.is_empty() || st.pending.values().any(|p| matches!(p, Pending::Steer)) {
        return;
    }
    if spec.tool == ToolKind::Kiro && !st.kiro.steers.is_empty() {
        if st.kiro.steers.iter().all(|s| s.acked) {
            let pending_end = st.deferred_turn_end.take();
            if let Some(clear) = kiro_recover_uninjected_steers(st) {
                out.push(clear);
            } else if st.queue.is_empty() {
                if let Some(stop_reason) = pending_end {
                    em.event(EventBody::TurnEnd {
                        stop_reason,
                        model: None,
                    });
                }
            }
        }
        return;
    }
    if !st.queue.is_empty() {
        // Fallback or later-queued prompt continues immediately via `drain_queued_prompt`:
        // clear any held `deferred_turn_end` so it cannot leak into a future turn or Interrupt.
        st.deferred_turn_end = None;
        return;
    }
    if let Some(stop_reason) = st.deferred_turn_end.take() {
        em.event(EventBody::TurnEnd {
            stop_reason,
            model: None,
        });
    }
}

fn handle_error(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    id: u64,
    kind: Pending,
    err: &Value,
) -> Result<Vec<Value>, String> {
    let mut out = vec![];
    let msg = err["data"]["message"]
        .as_str()
        .or(err["message"].as_str())
        .unwrap_or("ACP error")
        .to_string();
    // Kiro won't let two processes open a session at once; when it's taken, load only reports "Internal error", so check its lock file to explain
    if matches!(kind, Pending::Load) && spec.tool == ToolKind::Kiro {
        if let Some(pid) = spec.resume.as_deref().and_then(kiro_lock_holder) {
            return Err(format!(
                "This session is currently open in another Kiro process (PID {pid}); Kiro does not allow opening the same session simultaneously. \
                 Close that Kiro instance (for example, exit the terminal running kiro-cli) and resume again."
            ));
        }
    }
    if st.cursor.compact.is_some() && matches!(kind, Pending::Prompt | Pending::Session) {
        let pair = if kind == Pending::Session {
            (
                format!("Creating the new session for compaction failed: {msg}"),
                Some(ErrorDetail::new("compact.newSessionFailed").param("cause", msg)),
            )
        } else {
            (msg, None)
        };
        cursor_compact_fail(st, em, Some(pair), "error");
        return Ok(out);
    }
    return match kind {
        // Antigravity/OpenCode/generic ACP session/resume can fail when the session needs session/load (or fallback to session/new).
        Pending::Resume if !is_auth_error(&msg) => {
            if st.generic.enabled {
                if st.generic.can_load {
                    if let Some(sid) = spec.resume.as_deref() {
                        out.push(load_session(st, spec, em, sid));
                        return Ok(out);
                    }
                }
                out.push(fallback_to_new_session(st, spec, em, false));
                Ok(out)
            } else if let Some(sid) = spec.resume.as_deref() {
                out.push(load_session(st, spec, em, sid));
                Ok(out)
            } else {
                Err(login_hint_with(spec, &st.generic.auth_methods, &msg))
            }
        }
        // If the process went away after the session was created but before anything was said, some tools (Cursor) never saved the session and load reports not found.
        // Also if resuming across switched accounts or idle-released generic ACP sessions fails for a non-auth reason, start a fresh session with the handoff digest.
        Pending::Load if is_missing_session(&msg) || (spec.account_handoff.is_some() && !is_auth_error(&msg)) => {
            out.push(fallback_to_new_session(st, spec, em, false));
            Ok(out)
        }
        Pending::Session | Pending::Load | Pending::Resume
            if spec.tool != ToolKind::Cursor
                && (spec.tool != ToolKind::Acp || spec.auth_method.is_some())
                && !st.auth_tried
                && st.auth_method.is_some() =>
        {
            st.auth_tried = true;
            let mid = st.auth_method.clone().unwrap_or_default();
            out.push(st.req(Pending::Auth, "authenticate", json!({"methodId": mid})));
            Ok(out)
        }
        Pending::Auth | Pending::Session | Pending::Load | Pending::Resume | Pending::Init => {
            Err(login_hint_with(spec, &st.generic.auth_methods, &msg))
        }
        Pending::Prompt => {
            let failed_concurrent = st.concurrent_prompts.remove(&id);
            let has_earlier_prompt = st
                .pending
                .iter()
                .any(|(&k, p)| k < id && matches!(p, Pending::Prompt));
            let more_prompts = st.pending.values().any(|p| matches!(p, Pending::Prompt));
            if let (Some((seq, prompt)), true) = (failed_concurrent, has_earlier_prompt) {
                // An older CLI rejected a concurrent `session/prompt` while an earlier turn is still active:
                // latch unsupported for this process and queue the prompt for normal post-turn delivery.
                st.steer_unsupported = true;
                st.insert_queued(seq, prompt);
                return Ok(out);
            }
            if more_prompts {
                // An earlier prompt errored while a newer concurrent prompt is still in flight.
                em.event(EventBody::error(msg));
                if spec.tool == ToolKind::Qoder {
                    // Qoder <= 1.1.80 may have absorbed the concurrent prompt into the failing turn
                    // without ever resolving its JSON-RPC id: arm `orphan_grace` so we settle cleanly
                    // if no immediate resolution or `runPump` activity arrives.
                    st.qoder.orphan_grace = Some(QoderOrphanGrace {
                        since: crate::util::now_ms(),
                        stop_reason: Some("error".into()),
                    });
                }
                return Ok(out);
            }
            st.prompting = false;
            st.qoder.orphan_grace = None;
            st.clear_queue();
            st.steers.clear();
            st.deferred_steers.clear();
            st.deferred_turn_end = None;
            if spec.tool == ToolKind::Kiro {
                if let Some(clear) = kiro_discard_steers(st) {
                    out.push(clear);
                }
            }
            st.end_subagents();
            flush(st, em);
            if st.kiro.turn_credits > 0.0 {
                em.event(EventBody::Usage {
                    usage: Usage {
                        credits: st.kiro.turn_credits,
                        ..Default::default()
                    },
                });
                st.kiro.turn_credits = 0.0;
            }
            if spec.tool == ToolKind::Qoder {
                sync_qoder_usage(st, em);
            } else if spec.tool == ToolKind::Codebuddy {
                sync_codebuddy_usage(st, em);
            }
            st.agy.replay = None;
            st.agy.replay_hidden.clear();
            st.agy.prompt_subs.clear();
            st.agy.prompt_sub_order.clear();
            st.agy.prompt_discover_open.clear();
            mark_agy_prompt_error(st, &agy_brain_dir());
            if let Some(m) = st.agy.compact.take() {
                st.compact_manual = false;
                let duration_ms = u64::try_from((now_ms() - m.started).max(0)).ok();
                em.event(EventBody::Compact {
                    phase: "failed".into(),
                    trigger: Some("manual".into()),
                    pre_tokens: m.pre_tokens,
                    post_tokens: None,
                    duration_ms,
                });
            }
            em.event(EventBody::error(msg));
            em.event(EventBody::TurnEnd {
                stop_reason: Some("error".into()),
                model: None,
            });
            Ok(out)
        }
        Pending::Steer => {
            if err["code"].as_i64() == Some(-32601) {
                st.steer_unsupported = true;
            }
            if let Some((seq, prompt)) = st.steers.remove(&id) {
                st.insert_queued(seq, prompt);
            }
            if let Some(pos) = st.kiro.steers.iter().position(|s| s.rpc_id == id) {
                let entry = st.kiro.steers.remove(pos);
                st.insert_queued(entry.send_seq, entry.prompt);
            }
            settle_post_turn_steers(st, spec, em, &mut out);
            Ok(out)
        }
        Pending::SteerClear => {
            st.kiro.clearing_steer = false;
            Ok(out)
        }
        Pending::SetModel => {
            let target = st.switching.take().unwrap_or_default();
            // Generic ACP fallback: if legacy `session/set_model` returns -32601, retry once with `session/set_config_option`.
            if st.generic.enabled
                && !st.generic.config_model
                && !st.generic.model_fallback_tried
                && err["code"].as_i64() == Some(-32601)
                && !target.is_empty()
            {
                st.generic.config_model = true;
                st.generic.model_fallback_tried = true;
                if st.generic.model_config_id.is_empty() {
                    st.generic.model_config_id = "model".into();
                }
                out.push(set_model(st, &target));
                return Ok(out);
            }
            // The user picked again meanwhile: that pick goes next and decides the model
            if st.queued_model.is_some() {
                return Ok(out);
            }
            if spec.tool == ToolKind::Cursor { em.model_config_settled(); }
            // The process stays on its model: show that one again, the session would otherwise claim the new
            // one. Only while the session still names the rejected model: a newer pick may be on its way here
            let (message, detail) = match st.model_current.clone().filter(|c| *c != target) {
                Some(current) if em.model_replaced(&target, &current) => (
                    format!("Could not switch models, still on {current} (a model that just appeared after a refresh may need the process stopped and a new message sent): {msg}"),
                    ErrorDetail::new("model.switchFailedStillOn")
                        .param("current", current)
                        .param("cause", msg),
                ),
                _ => (
                    format!("Failed to switch model: {msg}"),
                    ErrorDetail::new("model.switchFailed").param("cause", msg),
                ),
            };
            em.event(EventBody::error_coded(detail, message));
            Ok(out)
        }
        Pending::SetEffort => {
            // Don't try again on every option update
            if st.opencode.enabled {
                handle_opencode_effort_error(st, em, msg);
                return Ok(out);
            }
            if st.generic.enabled {
                handle_generic_effort_error(st, em, msg);
                return Ok(out);
            }
            st.agy.effort = None;
            st.agy.thought_current = None;
            em.event(EventBody::error_coded(
                ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
                format!("Failed to set thinking level: {msg}"),
            ));
            Ok(out)
        }
        Pending::SetConfig => {
            let (id, value) = st.cursor.config_inflight.take().unwrap_or_default();
            if id == "model" {
                // The user picked again meanwhile (`SetModel` queued that pick): this one is simply dropped
                if st.cursor.config_queue.iter().any(|(k, _)| k == "model") {
                    st.cursor.model_retried = false;
                    return Ok(out);
                }
                // Cursor asks its server for the model list on every switch and reports a failed request as
                // "Invalid model value", so one retry usually goes through
                if !st.cursor.model_retried {
                    st.cursor.model_retried = true;
                    st.cursor.config_queue.insert(0, (id, value));
                    return Ok(out);
                }
                st.cursor.model_retried = false;
                // The queued parameters were for that model; they go again with the next attempt
                st.cursor.config_queue.retain(|(k, _)| k == "model");
                match st.cursor.config_model.clone().filter(|c| *c != value) {
                    // Cursor stays on another model: the session goes back to it, with its parameters, and
                    // nothing is retried behind the user's back (the session no longer names the new model)
                    Some(current) => {
                        st.cursor.config_queue.clear();
                        st.cursor.wanted.clear();
                        // Cursor's own values for its model: the session's were picked for the rejected one.
                        // Not when the session names another model by now: that pick is on its way here
                        let (message, detail) = if em.model_config_restored(&value, &current, st.cursor.config_options.clone()) {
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
                    // Switching to the model Cursor is already on only reads its parameters: try again later
                    None => {
                        em.model_config_settled();
                        st.cursor.model_failed = Some(value);
                        em.event(EventBody::error_coded(
                            ErrorDetail::new("model.switchRetryNext").param("cause", msg.clone()),
                            format!("Could not switch models; it will be tried again with the next message: {msg}"),
                        ));
                    }
                }
            } else {
                st.cursor.wanted.retain(|(k, _)| *k != id);
                let actual = st.cursor.config_options.iter().find(|o| o.id == id).map(|o| o.current_value.clone()).unwrap_or_default();
                em.model_config_value(&id, &actual);
                em.event(EventBody::error_coded(
                    ErrorDetail::new("model.paramSwitchFailed").param("cause", msg.clone()),
                    format!("Could not change model parameter: {msg}"),
                ));
            }
            Ok(out)
        }
        Pending::Other if qoder_orphaned_prompt_settled(st, em, id) => Ok(out),
        Pending::AgyResume | Pending::Other => Ok(out),
    };
}

fn handle_result(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    id: u64,
    kind: Pending,
    r: &Value,
) -> Result<Vec<Value>, String> {
    let mut out = vec![];
    match kind {
        Pending::Init => {
            let http_mcp_ok = r["agentCapabilities"]["mcpCapabilities"]["http"] == true;
            if spec.tool != ToolKind::Acp
                && spec.mcp_servers.iter().any(|server| server["type"] == "http")
                && !http_mcp_ok
            {
                return Err("This tool does not advertise HTTP MCP support; use stdio or change its tool scope".into());
            }
            st.image_ok = r["agentCapabilities"]["promptCapabilities"]["image"]
                .as_bool()
                .unwrap_or(false);
            st.can_resume = r["agentCapabilities"]["sessionCapabilities"]["resume"].is_object();
            if st.generic.enabled {
                st.generic.http_mcp_ok = http_mcp_ok;
                st.generic.can_load = r["agentCapabilities"]["loadSession"].as_bool().unwrap_or(false);
                st.generic.auth_methods = r["authMethods"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| {
                        m["id"]
                            .as_str()
                            .or_else(|| m["name"].as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .collect();
            }
            st.qoder.prompt_queueing = spec.tool == ToolKind::Qoder
                && r["agentCapabilities"]["_meta"]["qoder"]["promptQueueing"].as_bool() == Some(true);
            // If an explicit auth_method (e.g. "gemini-api-key") is selected for the session,
            // authenticate upfront before session/new so it wins over host cached OAuth.
            if let Some(explicit) = &spec.auth_method {
                st.auth_method = Some(explicit.clone());
                st.auth_tried = true;
                out.push(st.req(Pending::Auth, "authenticate", json!({"methodId": explicit})));
            } else {
                // Antigravity, OpenCode, and generic ACP agents may open a browser on authenticate;
                // never auto-invoke authenticate unless explicitly configured.
                st.auth_method = r["authMethods"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|m| m["id"].as_str())
                    .filter(|_| !matches!(spec.tool, ToolKind::Antigravity | ToolKind::Opencode | ToolKind::Acp))
                    .map(str::to_string);
                out.push(new_or_load(st, spec, em));
            }
        }
        Pending::Auth => out.push(new_or_load(st, spec, em)),
        Pending::Session | Pending::Load | Pending::Resume => {
            // The fresh session that replaces the compacted one
            let compacted = match &st.cursor.compact {
                Some(c) if c.replacing && kind == Pending::Session => st.cursor.compact.take(),
                _ => None,
            };
            if let Some(c) = &compacted {
                // Sent after the model switch below, like the parameters restored on a resume
                st.cursor.config_queue = c.saved.clone();
                st.cursor.wanted = c.saved.clone();
            }
            if let Some(sid) = r["sessionId"].as_str() {
                st.session_id = Some(sid.to_string());
                em.external_id(sid);
            } else if let (true, Some(sid)) = (st.resumed, &spec.resume) {
                st.session_id = Some(sid.clone());
            }
            flush(st, em);
            st.loading = false;
            if st.agy.enabled {
                if let Some(sid) = st.session_id.as_deref() {
                    let dir = agy_brain_dir();
                    st.agy.parent_transcript.seed_stamp(&dir, sid);
                    st.agy.wake_from = count_agy_transcript_steps(&dir, sid);
                }
                st.agy.pending_flush = None;
                if matches!(kind, Pending::Load | Pending::Resume) {
                    // Guard the first prompt after resume against any pre-turn history agy may still replay.
                    st.agy.last_streamed_steps = 0;
                }
            }
            if st.resumed {
                let ctx = match spec.tool {
                    ToolKind::Cursor => st.session_id.as_deref().and_then(cursor_context),
                    ToolKind::Qoder => st.session_id.as_deref().and_then(qoder_context),
                    _ => None,
                };
                if let Some(p) = ctx {
                    em.context(p);
                }
            }
            if kind == Pending::Session {
                if spec.tool == ToolKind::Qoder {
                    st.qoder.usage_seeded = true;
                } else if spec.tool == ToolKind::Codebuddy {
                    st.codebuddy.usage_seeded = true;
                    st.codebuddy.turn_credits = 0.0;
                    st.codebuddy.acp_credited_advance = 0.0;
                } else if spec.tool == ToolKind::Opencode {
                    st.opencode.seen_cost_usd = 0.0;
                    st.opencode.turn_cost_usd = 0.0;
                } else if spec.tool == ToolKind::Acp {
                    st.generic.seen_cost_usd = 0.0;
                    st.generic.turn_cost_usd = 0.0;
                    st.generic.turn_credits = 0.0;
                }
            } else if matches!(kind, Pending::Load | Pending::Resume) {
                if spec.tool == ToolKind::Qoder {
                    seed_qoder_usage(st);
                } else if spec.tool == ToolKind::Codebuddy {
                    seed_codebuddy_usage(st);
                } else if spec.tool == ToolKind::Opencode {
                    seed_opencode_usage(st);
                } else if spec.tool == ToolKind::Acp {
                    st.generic.seen_cost_usd = st.generic.seen_cost_usd.max(em.session_cost_usd());
                    st.generic.turn_cost_usd = 0.0;
                    st.generic.turn_credits = 0.0;
                }
            }
            let agy = spec.tool == ToolKind::Antigravity;
            let opencode = spec.tool == ToolKind::Opencode;
            let generic = spec.tool == ToolKind::Acp;
            let mut models = if agy { antigravity_models(r) } else { parse_models(r) };
            if agy { read_thought_level(st, r); }
            let mut opencode_active_model: Option<String> = None;
            let mut opencode_has_config = false;
            let mut generic_config_current: Option<String> = None;
            let mut generic_active_model: Option<String> = None;
            let mut generic_has_config = false;
            if opencode {
                let has_legacy_models = r["models"]["availableModels"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty());
                let has_config_model = r["configOptions"].as_array().is_some_and(|arr| {
                    arr.iter()
                        .any(|o| o["id"].as_str() == Some("model") || o["category"].as_str() == Some("model"))
                });
                st.opencode.config_model = has_config_model && !has_legacy_models;
                opencode_has_config = read_opencode_effort(st, r);
                if opencode_has_config {
                    if let Some(cur_model) = opencode_config_model_id(r) {
                        if let Some(pos) = models.iter().position(|m| m.id == cur_model) {
                            models[pos].efforts = st.opencode.effort_levels.clone();
                            // On a fresh session, `currentValue` is OpenCode's default model: keep it first
                            // so "Tool Default" in the new-session picker inherits its efforts.
                            if kind == Pending::Session && pos > 0 {
                                let active = models.remove(pos);
                                models.insert(0, active);
                            }
                        }
                        opencode_active_model = Some(cur_model);
                    }
                }
            }
            if generic {
                if let Some((cid, cur)) = config_model_option(r) {
                    st.generic.config_model = true;
                    st.generic.model_config_id = cid;
                    generic_config_current = cur;
                }
                generic_has_config = read_generic_effort(st, r);
                if generic_has_config {
                    let cur_model = generic_config_current
                        .clone()
                        .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
                    if let Some(cur_id) = cur_model.as_deref() {
                        if let Some(pos) = models.iter().position(|m| m.id == cur_id) {
                            models[pos].efforts = st.generic.effort_levels.clone();
                            if kind == Pending::Session && pos > 0 {
                                let active = models.remove(pos);
                                models.insert(0, active);
                            }
                        }
                    }
                    generic_active_model = cur_model;
                }
            }
            st.cursor.parameterized = spec.tool == ToolKind::Cursor && r["configOptions"].is_array();
            if st.cursor.parameterized { apply_config_options(st, r); }
            else if spec.tool == ToolKind::Cursor { em.model_config_settled(); }
            // Antigravity's currentModelId is a model+level variant; OpenCode v2 and generic ACP v1 servers
            // report the current model in `configOptions[category=="model" || id=="model"].currentValue`.
            let current = if opencode {
                opencode_config_model_id(r)
            } else if generic {
                generic_config_current
            } else if agy {
                config_params(r).and_then(|(m, _)| m)
            } else {
                None
            }
            .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
            // If the model recorded on the session (picked at creation or switched later) differs from the tool's current one, switch to it
            let queued_config = std::mem::take(&mut st.cursor.config_queue);
            let want = st
                .want_model
                .take()
                .or(spec.model.clone())
                .map(|m| if st.cursor.parameterized { base_model(&m).to_string() } else { m })
                .filter(|m| !m.is_empty());
            let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
            if st.cursor.parameterized {
                let use_spec = !st.cursor.spec_params_stale && want.as_deref().is_some_and(|w| listed(w));
                // Always switch, even to the model Cursor is already on: only that answer lists the model's parameters
                let target = match (&want, &current) {
                    (Some(w), _) if listed(w) => Some(w.clone()),
                    (Some(w), Some(c)) => {
                        em.event(EventBody::error_coded(
                            ErrorDetail::new("model.cursorMissingFallback").param("wanted", w.clone()).param("current", c.clone()),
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
                    Some(t) => st.cursor.config_queue.insert(0, ("model".into(), t)),
                    None => em.model_config_settled(),
                }
                if use_spec {
                    // Old sessions saved the parameters in the model string; `reasoning_effort` was later split into per-model ids
                    if let Some(params) = spec.model.as_deref().and_then(|m| m.split_once('[')).map(|(_, p)| p.trim_end_matches(']')) {
                        for param in params.split(',') {
                            if let Some((id, value)) = param.split_once('=') {
                                st.cursor.wanted.push((id.trim().into(), value.trim().into()));
                            }
                        }
                    }
                    // Restore after the model switch, before any queued user prompt.
                    for o in spec.model_config_options.iter().filter(|o| !o.current_value.is_empty()) {
                        st.cursor.wanted.retain(|(k, _)| *k != o.id);
                        st.cursor.wanted.push((o.id.clone(), o.current_value.clone()));
                    }
                    let wanted = st.cursor.wanted.clone();
                    st.cursor.config_queue.extend(wanted);
                }
                st.cursor.config_queue.extend(queued_config);
                em.models(models);
            } else {
                if agy {
                    st.agy.models = models.clone();
                    st.agy.model = current.clone();
                    let active = want.as_deref().filter(|w| listed(w)).or(current.as_deref());
                    if let Some(m) = active.and_then(|id| st.agy.models.iter().find(|o| o.id == id)) {
                        if st.agy.effort.as_deref().is_some_and(|e| !m.efforts.iter().any(|l| l == e)) {
                            st.agy.effort = None;
                        }
                    }
                }
                let wanted = want.filter(|w| listed(w));
                if opencode {
                    // Publish OpenCode's merged models BEFORE `em.model(c)` so the active model's live efforts
                    // are already in place when `em.model` sanitizes the session's effort.
                    em.opencode_models(models, opencode_active_model.as_deref(), kind != Pending::Session);
                } else if generic && generic_has_config {
                    em.generic_acp_models(models, generic_active_model.as_deref(), kind != Pending::Session);
                } else {
                    em.models(models);
                }
                st.model_current = current.clone();
                match (wanted, &current) {
                    (Some(w), c) if c.as_deref() != Some(w.as_str()) => out.push(set_model(st, &w)),
                    (_, Some(c)) => {
                        if opencode
                            && opencode_has_config
                            && st
                                .opencode
                                .effort
                                .as_deref()
                                .is_some_and(|e| !st.opencode.effort_levels.iter().any(|l| l == e))
                        {
                            st.opencode.effort = None;
                        }
                        if generic
                            && generic_has_config
                            && st
                                .generic
                                .effort
                                .as_deref()
                                .is_some_and(|e| !st.generic.effort_levels.iter().any(|l| l == e))
                        {
                            st.generic.effort = None;
                        }
                        em.model(c);
                    }
                    _ => {}
                }
                st.cursor.config_queue.extend(queued_config);
            }
            let modes = r["modes"]["availableModes"].as_array().cloned().unwrap_or_default();
            if modes.is_empty() && opencode {
                let (plan, base) = opencode_config_modes(r);
                st.plan_mode = plan;
                st.base_mode = base;
            } else if modes.is_empty() && generic {
                if let Some((cid, plan, base)) = config_mode_option(r) {
                    st.generic.mode_config_id = Some(cid);
                    st.plan_mode = plan;
                    st.base_mode = base;
                }
            } else {
                st.generic.mode_config_id = None;
                st.plan_mode = modes
                    .iter()
                    .filter_map(|m| m["id"].as_str())
                    .find(|id| id.to_ascii_lowercase().contains("plan"))
                    .map(str::to_string);
                st.base_mode = r["modes"]["currentModeId"]
                    .as_str()
                    .filter(|m| !m.to_ascii_lowercase().contains("plan"))
                    .map(str::to_string)
                    .or_else(|| {
                        modes
                            .iter()
                            .filter_map(|m| m["id"].as_str())
                            .find(|id| !id.to_ascii_lowercase().contains("plan"))
                            .map(str::to_string)
                    });
            }
            if st.native_modes {
                st.native_mode = r["modes"]["currentModeId"].as_str().map(str::to_string);
            }
            if st.perm == "plan" || st.native_modes {
                if let Some(m) = apply_mode(st, false) {
                    out.push(m);
                }
            }
            if let Some(c) = compacted {
                cursor_compact_done(st, spec, em, c);
            } else if st.queue.is_empty() {
                em.status(SessionStatus::Idle, None);
            }
        }
        Pending::Prompt if st.cursor.compact.is_some() => {
            out.extend(cursor_compact_summarized(st, spec, em, r));
        }
        Pending::Prompt => {
            st.concurrent_prompts.remove(&id);
            let more_prompts = st.pending.values().any(|p| matches!(p, Pending::Prompt));
            if more_prompts {
                // Earlier concurrent prompt finished/yielded while a newer `session/prompt` is still active
                // (Antigravity `YieldTurn` or Qoder mid-turn drain): settle its incremental usage/errors only,
                // keeping active turn state, background tasks, and `st.prompting` alive for the latest prompt.
                flush(st, em);
                if let Some(msg) = meta_error(r) {
                    em.event(EventBody::error(login_hint_with(spec, &st.generic.auth_methods, &msg)));
                }
                if spec.tool == ToolKind::Opencode {
                    if let Some(usage) = take_opencode_prompt_usage(st, r) {
                        em.event(EventBody::Usage { usage });
                    }
                } else if spec.tool == ToolKind::Acp {
                    if let Some(usage) = take_generic_prompt_usage(st, r) {
                        em.event(EventBody::Usage { usage });
                    }
                }
            if spec.tool == ToolKind::Antigravity {
                    if let Some(usage) = prompt_usage(&r["usage"]) {
                        em.event(EventBody::Usage { usage });
                    }
                } else if spec.tool == ToolKind::Qoder {
                    sync_qoder_usage(st, em);
                    if let Some(p) = st.session_id.as_deref().and_then(qoder_context) {
                        em.context(p);
                    }
                    // Qoder <= 1.1.80 absorbs concurrent mid-turn prompts into the first prompt's turn
                    // without ever resolving their JSON-RPC ids; arm a short grace timer so we settle cleanly
                    // if no immediate resolution (Qoder >= 1.1.101) or `runPump` follow-up activity arrives.
                    st.qoder.orphan_grace = Some(QoderOrphanGrace {
                        since: crate::util::now_ms(),
                        stop_reason: r["stopReason"].as_str().map(str::to_string),
                    });
                }
                return Ok(out);
            }
            st.qoder.orphan_grace = None;
            if st.agy.enabled {
                settle_agy_prompt_bg(st, em);
            }
            flush(st, em);
            let meta_err = meta_error(r);
            if let Some(msg) = meta_err.as_ref() {
                em.event(EventBody::error(login_hint_with(spec, &st.generic.auth_methods, msg)));
            }
            if st.kiro.turn_credits > 0.0 {
                em.event(EventBody::Usage {
                    usage: Usage {
                        credits: st.kiro.turn_credits,
                        ..Default::default()
                    },
                });
                st.kiro.turn_credits = 0.0;
            }
            if spec.tool == ToolKind::Qoder {
                sync_qoder_usage(st, em);
            } else if spec.tool == ToolKind::Codebuddy {
                sync_codebuddy_usage(st, em);
            }
            let ctx = match spec.tool {
                ToolKind::Cursor => st.session_id.as_deref().and_then(cursor_context),
                ToolKind::Qoder => st.session_id.as_deref().and_then(qoder_context),
                _ => None,
            };
            if let Some(p) = ctx {
                em.context(p);
            }
            let limit_left = (spec.tool == ToolKind::Antigravity).then(|| antigravity_limit(&st.agy.last_reply)).flatten();
            if let Some(left) = limit_left {
                // Which window ran out isn't said; one resetting within 5 hours is the 5-hour one
                let limit = if left <= 5 * 3_600_000 { "five_hour" } else { "seven_day" };
                em.event(crate::adapters::limit_hit(Some(crate::util::now_ms() + left), Some(limit.into())));
            }
            let stop_reason = r["stopReason"].as_str().map(str::to_string);
            let steps_ref = if st.agy.enabled {
                st.agy.replay = None;
                st.agy.replay_hidden.clear();
                let steps = st.agy.parent_transcript.steps.clone();
                settle_agy_compactions(st, spec, em, &steps);
                record_agy_prompt_end(st, &steps);
                Some(steps)
            } else {
                None
            };
            if spec.tool == ToolKind::Opencode {
                if let Some(usage) = take_opencode_prompt_usage(st, r) {
                    em.event(EventBody::Usage { usage });
                }
            } else if spec.tool == ToolKind::Acp {
                if let Some(usage) = take_generic_prompt_usage(st, r) {
                    em.event(EventBody::Usage { usage });
                }
            }
            if spec.tool == ToolKind::Antigravity {
                if let Some(usage) = prompt_usage(&r["usage"]) {
                    em.event(EventBody::Usage { usage });
                } else if r["usage"].is_null() {
                    if let Some(steps) = steps_ref.as_deref() {
                        let end = st.agy.wake_from.min(steps.len());
                        let mut emitted = std::collections::HashSet::new();
                        if st.agy.pre_turn_steps < end {
                            let mut sum = Usage::default();
                            let mut any = false;
                            for (idx, step) in steps.iter().enumerate().take(end).skip(st.agy.pre_turn_steps) {
                                if let Some(u) = agy_step_usage(step) {
                                    emitted.insert(idx);
                                    sum.add(&u);
                                    any = true;
                                }
                            }
                            if any {
                                em.event(EventBody::Usage { usage: sum });
                            }
                        }
                        if let Some(pf) = st.agy.pending_flush.as_mut() {
                            pf.needs_usage = true;
                            pf.emitted_usage_steps = emitted;
                        }
                    }
                }
            }
            let aborted = stop_reason.as_deref() == Some("cancelled")
                || meta_err.is_some()
                || limit_left.is_some();
            if aborted {
                st.deferred_steers.clear();
                st.clear_queue();
            } else if !st.deferred_steers.is_empty() {
                for (seq, p) in std::mem::take(&mut st.deferred_steers) {
                    st.insert_queued(seq, p);
                }
            }
            let should_watch = st.agy.enabled
                && steps_ref.as_deref().is_some_and(|steps| {
                    agy_needs_watch_after_prompt(
                        st,
                        steps,
                        meta_err.is_some(),
                        limit_left.is_some(),
                        stop_reason.as_deref() == Some("cancelled"),
                    )
                });
            if should_watch {
                if let Some(sid) = st.session_id.clone() {
                    let mut watch = AgyWatch::new(
                        sid,
                        agy_brain_dir(),
                        st.agy.pre_turn_steps,
                        st.agy.wake_from,
                        stop_reason,
                        std::mem::take(&mut st.agy.pending_calls),
                        std::mem::take(&mut st.agy.send_baselines),
                        st.perm != "bypass",
                    )
                    .with_open_bg_calls(std::mem::take(&mut st.agy.open_bg_calls))
                    .with_pending_flush(st.agy.pending_flush.take())
                    .with_parent_transcript(st.agy.parent_transcript.clone());
                    watch.adopt_prompt_subs(
                        std::mem::take(&mut st.agy.prompt_sub_order),
                        std::mem::take(&mut st.agy.prompt_subs),
                        st.agy.prompt_discover_step,
                        std::mem::take(&mut st.agy.prompt_discover_open),
                    );
                    watch.adopt(std::mem::take(&mut st.agy.carry));
                    watch.adopt_bg(std::mem::take(&mut st.agy.bg_tasks), std::mem::take(&mut st.agy.seen_system_steps));
                    // The turn ends now; subagents and background tasks go on in the background
                    watch.detached = true;
                    // One pass right away, so tasks that already finished are picked up without waiting for a tick
                    let step = step_agy_watch(&mut watch, spec, em, &mut st.next_id, &mut st.pending);
                    mark_watch_settled(st, Some(spec), em, &mut watch);
                    st.prompting = false;
                    st.end_subagents();
                    // A wakeup already seen in this pass reopened the turn: that one ends it.
                    // If fallback prompts are queued in `st.queue`, hold TurnEnd so `drain_queued_prompt`
                    // continues the turn without triggering premature Idle or `restart_pending` teardown.
                    let reopened = watch.reopened;
                    let has_queued = !aborted && !st.queue.is_empty();
                    if !reopened && !has_queued {
                        em.event(EventBody::TurnEnd { stop_reason: watch.stop_reason.clone(), model: None });
                    }
                    match step {
                        AgyStep::Done(req) => {
                            remember_agy_wake_progress(st, &watch);
                            st.agy.preserve_parent_from(&mut watch);
                            st.agy.carry.unresumed_items.append(&mut watch.unresumed_items);
                            out.extend(req);
                            if reopened && !has_queued {
                                em.event(agy_wake_end(&watch));
                            }
                        }
                        AgyStep::CycleEnd => {
                            remember_agy_wake_progress(st, &watch);
                            if reopened {
                                watch.reopened = false;
                                if !has_queued {
                                    em.event(agy_wake_end(&watch));
                                }
                            }
                            watch.wake = false;
                            watch.wake_failed = false;
                            st.agy.install_watch(watch);
                        }
                        AgyStep::Wait => {
                            st.agy.install_watch(watch);
                        }
                    }
                    return Ok(out);
                }
            }
            for (_, mut t) in st.agy.prompt_subs.drain() {
                let mut close_out = vec![];
                t.lane.close_all(&mut close_out);
                for body in close_out {
                    em.event(body);
                }
            }
            st.agy.prompt_sub_order.clear();
            st.agy.prompt_discover_open.clear();
            for (id, _) in st.agy.pending_calls.drain() {
                em.event(EventBody::ToolResult {
                    id,
                    output: String::new(),
                    is_error: false,
                });
            }
            for mut t in st.agy.bg_tasks.drain(..) {
                if !t.done {
                    if let Some(id) = t.tc_id.take() {
                        if let Some(tool) = st.tools.get_mut(&id) {
                            tool.done = true;
                        }
                        em.event(EventBody::ToolResult {
                            id,
                            output: String::new(),
                            is_error: false,
                        });
                    }
                }
            }
            st.agy.open_bg_calls.clear();
            st.agy.seen_system_steps.clear();
            if st.agy.enabled {
                em.background_tasks(current_agy_tasks(st));
            }
            st.prompting = false;
            st.end_subagents();
            let steer_in_flight =
                !st.steers.is_empty() || st.pending.values().any(|p| matches!(p, Pending::Steer));
            if aborted {
                st.steers.clear();
                st.deferred_turn_end = None;
                if spec.tool == ToolKind::Kiro {
                    if let Some(clear) = kiro_discard_steers(st) {
                        out.push(clear);
                    }
                }
                em.event(EventBody::TurnEnd {
                    stop_reason,
                    model: None,
                });
            } else if steer_in_flight {
                // One or more `Pending::Steer` RPCs are still in flight (CodeBuddy or Kiro):
                // hold TurnEnd until they all settle via `settle_post_turn_steers`.
                st.deferred_turn_end = Some(stop_reason);
            } else if spec.tool == ToolKind::Kiro && !st.kiro.steers.is_empty() {
                if st.kiro.steers.iter().all(|s| s.acked) {
                    // Kiro finished without injecting buffered steer(s): clear its buffer and run them as normal prompts.
                    if let Some(clear) = kiro_recover_uninjected_steers(st) {
                        out.push(clear);
                    } else if st.queue.is_empty() {
                        em.event(EventBody::TurnEnd {
                            stop_reason,
                            model: None,
                        });
                    }
                } else {
                    st.deferred_turn_end = Some(stop_reason);
                }
            } else if !st.queue.is_empty() {
                // Fallback steer prompts wait in `st.queue`: keep the turn open so `drain_queued_prompt`
                // dispatches them immediately without triggering premature Idle or `restart_pending` teardown.
            } else {
                em.event(EventBody::TurnEnd {
                    stop_reason,
                    model: None,
                });
            }
        }
        Pending::Steer => {
            if let Some((seq, prompt)) = st.steers.remove(&id) {
                // CodeBuddy `session/steer`: `{steered: true}` is buffered into the active turn;
                // `{steered: false, reason: "idle"|"stale"}` means the turn just ended, so fall back to `session/prompt`.
                if r["steered"].as_bool() != Some(true) {
                    st.insert_queued(seq, prompt);
                }
            } else if let Some(pos) = st.kiro.steers.iter().position(|s| s.rpc_id == id) {
                // Kiro `_session/steer`: `{queued: true, messageId?}` or `{queued: false, dropped}`.
                if r["queued"].as_bool() == Some(false) {
                    let entry = st.kiro.steers.remove(pos);
                    st.insert_queued(entry.send_seq, entry.prompt);
                } else {
                    st.kiro.steers[pos].acked = true;
                    if let Some(mid) = r["messageId"].as_str().filter(|s| !s.is_empty()) {
                        st.kiro.steers[pos].message_id = Some(mid.to_string());
                    }
                }
            }
            settle_post_turn_steers(st, spec, em, &mut out);
        }
        Pending::SteerClear => {
            st.kiro.clearing_steer = false;
        }
        Pending::SetModel => {
            if let Some(m) = st.switching.take() {
                st.model_current = Some(m.clone());
                if st.agy.enabled {
                    st.agy.model = Some(m.clone());
                    read_thought_level(st, r);
                    if st.agy.effort.as_deref().is_some_and(|e| !agy_model_supports_effort(st, e)) {
                        st.agy.effort = None;
                    }
                }
                if st.opencode.enabled {
                    if read_opencode_effort(st, r) {
                        let ret_model = opencode_config_model_id(r);
                        let target = ret_model.as_deref().unwrap_or(m.as_str());
                        em.model_efforts(target, st.opencode.effort_levels.clone());
                        // Only drop desired effort when this switch is the latest pick (not superseded by
                        // `queued_model`) and the returned `configOptions` actually describe target model `m`.
                        if st.queued_model.is_none()
                            && ret_model.as_deref().map_or(true, |ret| ret == m)
                            && st
                                .opencode
                                .effort
                                .as_deref()
                                .is_some_and(|e| !st.opencode.effort_levels.iter().any(|l| l == e))
                        {
                            st.opencode.effort = None;
                        }
                    } else {
                        // Response lacked `configOptions` (e.g. OpenCode v1 legacy `session/set_model`):
                        // clear previous model's cached effort options so stale levels never leak.
                        st.opencode.clear_effort_options();
                    }
                }
                if st.generic.enabled {
                    if let Some((cid, _)) = config_model_option(r) {
                        st.generic.config_model = true;
                        st.generic.model_config_id = cid;
                    }
                    if read_generic_effort(st, r) {
                        let ret_model = config_model_option(r).and_then(|(_, cur)| cur);
                        let target = ret_model.as_deref().unwrap_or(m.as_str());
                        em.model_efforts(target, st.generic.effort_levels.clone());
                        if st.queued_model.is_none()
                            && ret_model.as_deref().map_or(true, |ret| ret == m)
                            && st
                                .generic
                                .effort
                                .as_deref()
                                .is_some_and(|e| !st.generic.effort_levels.iter().any(|l| l == e))
                        {
                            st.generic.effort = None;
                        }
                    } else {
                        st.generic.clear_effort_options();
                    }
                }
                // The session already names it (the hub records a pick before sending it); a newer pick, queued
                // here or still on its way, keeps the session on that one
                if st.queued_model.is_none() {
                    em.model_replaced(&m, &m);
                }
            }
            if spec.tool == ToolKind::Cursor { em.model_config_settled(); }
        }
        Pending::SetConfig => {
            if st.cursor.config_inflight.take().is_some_and(|(id, _)| id == "model") { st.cursor.model_retried = false; }
            apply_config_options(st, r);
            publish_config(st, em);
        }
        Pending::SetEffort => {
            if st.opencode.enabled {
                st.opencode.effort_inflight = None;
                read_opencode_effort(st, r);
            } else if st.generic.enabled {
                st.generic.effort_inflight = None;
                read_generic_effort(st, r);
            } else {
                read_thought_level(st, r);
            }
        }
        Pending::AgyResume => {
            st.agy.carry.unresumed_items.clear();
            st.agy.last_streamed_steps = st.agy.last_streamed_steps.max(st.agy.wake_from);
        }
        Pending::Other => {
            qoder_orphaned_prompt_settled(st, em, id);
        }
    }
    Ok(out)
}

fn handle_request(
    st: &mut State,
    spec: &StartSpec,
    v: &Value,
    method: &str,
    params: &Value,
    em: &Emitter,
) -> Result<Vec<Value>, String> {
    let mut out = vec![];
    if method == "session/request_permission" {
        st.qoder.orphan_grace = None;
        flush(st, em);
        let rid = v["id"].to_string();
        let tc = &params["toolCall"];
        let tc_id = tc["toolCallId"].as_str().unwrap_or("");
        let known = st.tools.get(tc_id).cloned().unwrap_or_default();
        let req_kind = tc["kind"]
            .as_str()
            .filter(|k| !k.is_empty())
            .or((!known.kind.is_empty()).then_some(known.kind.as_str()));
        let req_name = meta_tool_name(tc)
            .or(tc["name"].as_str())
            .filter(|n| !n.is_empty() && !matches!(*n, "tool" | "other"))
            .unwrap_or(known.name.as_str());
        let title = tc["title"]
            .as_str()
            .map(str::to_string)
            .unwrap_or(known.title.clone());
        // Kiro names MCP tools bare (`review_scope`, title `Running: @yi_review/review_scope`) but attaches the
        // structured identity; its plan agent ignores `--trust-tools`, so gateway calls must be recognized here
        let mcp_name = kiro_mcp_identity(params);
        let guard_name = mcp_name.as_deref().unwrap_or(req_name);
        let options: Vec<PermissionOption> = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| PermissionOption {
                id: o["optionId"].as_str().unwrap_or("").to_string(),
                label: o["name"].as_str().unwrap_or("").to_string(),
                kind: o["kind"].as_str().unwrap_or("").to_string(),
                label_key: None,
            })
            .collect();
        // Allow everything, or accept-edits mode and this is a file edit
        let is_edit = req_kind == Some("edit") || req_name == "edit" || !known.diffs.is_empty();
        // Antigravity asks the user questions through request_permission with an `interaction_` id; the options are answers
        let question = tc_id.starts_with("interaction_");
        if !question && (st.perm == "bypass" || (st.perm == "acceptEdits" && is_edit)) {
            // Prefer "allow once": choosing "allow for this session" in Qoder also switches it into accept-edits mode
            let once = options.iter().find(|o| o.kind == "allow_once");
            if let Some(o) = once.or_else(|| options.iter().find(|o| o.kind.starts_with("allow"))) {
                out.push(json!({"jsonrpc":"2.0","id":v["id"],
                    "result":{"outcome":{"outcome":"selected","optionId":o.id}}}));
                return Ok(out);
            }
        }
        // A yi_browser, yi_memory, yi_session, yi_review or yi_console call: the gateway enforces role, plan mode, write policy and secret checks.
        if !question && known.diffs.is_empty() {
            if let Some(name) = gateway_tool(guard_name, req_kind, &title, &tc["rawInput"]) {
                if em.browser_tool_allowed(&name)
                    || (name == "mcp__yi_computer_use__desktop_guide" && em.desktop_tool_allowed(&name))
                    || em.memory_tool_allowed(&name)
                    || em.session_tool_allowed(&name)
                    || em.review_tool_allowed(&name)
                    || em.console_tool_allowed(&name)
                    || em.bot_tool_allowed(&name)
                {
                    if let Some(o) = options.iter().find(|o| o.kind == "allow_once").or_else(|| options.iter().find(|o| o.kind.starts_with("allow"))) {
                        out.push(json!({"jsonrpc":"2.0","id":v["id"],
                            "result":{"outcome":{"outcome":"selected","optionId":o.id}}}));
                        return Ok(out);
                    }
                }
            }
        }
        st.perms.insert(rid.clone(), v["id"].clone());
        agy_detached_permission(st, params);
        if st.agy.watch.is_some() {
            em.watch_active(true);
        }
        em.event(EventBody::PermissionRequest {
            request_id: rid,
            tool_name: if req_name.is_empty() {
                "tool".into()
            } else {
                req_name.to_string()
            },
            title,
            title_detail: None,
            input: tc["rawInput"].clone(),
            options,
            questions: vec![],
        });
    } else if method == "cursor/ask_question" {
        // Cursor's question extension: {toolCallId, title, questions: [{id, prompt, options: [{id, label}], allowMultiple}]},
        // options only, no free text. When this method isn't supported, it falls back to one request_permission per question
        flush(st, em);
        let rid = v["id"].to_string();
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
        st.cursor.asks.insert(rid.clone(), v["id"].clone());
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
    } else if method == "elicitation/create" {
        st.qoder.orphan_grace = None;
        // ACP form elicitation (Antigravity's `ask_question` and MCP form elicitations):
        // {sessionId, toolCallId?, mode: "form", message, requestedSchema: {type: "object", properties: {...}}}
        flush(st, em);
        let tc_id = params["toolCallId"].as_str().unwrap_or("");
        let fallback_input = (!tc_id.is_empty()).then(|| st.tools.get(tc_id).map(|t| &t.input)).flatten();
        if let Some((questions, fields)) = parse_elicitation(params, fallback_input) {
            st.elicit_seq += 1;
            let rid = if tc_id.is_empty() {
                format!("elicit:{}", st.elicit_seq)
            } else {
                format!("elicit:{tc_id}:{}", st.elicit_seq)
            };
            let input = fallback_input
                .filter(|inp| !inp.is_null() && *inp != &json!({}))
                .cloned()
                .unwrap_or_else(|| params.clone());
            st.elicits.insert(rid.clone(), PendingElicit { rpc_id: v["id"].clone(), fields });
            agy_detached_permission(st, params);
            if st.agy.watch.is_some() {
                em.watch_active(true);
            }
            let (title, title_detail) = elicit_title(spec.tool, spec.acp_agent_name.as_deref(), params["message"].as_str());
            em.event(EventBody::PermissionRequest {
                request_id: rid,
                tool_name: "ask_question".into(),
                title,
                title_detail,
                input,
                options: crate::adapters::question_options(),
                questions,
            });
        } else {
            out.push(json!({"jsonrpc":"2.0","id":v["id"],"result":{"action":"decline"}}));
        }
    } else {
        out.push(json!({"jsonrpc":"2.0","id":v["id"],
            "error":{"code":-32601,"message":"not supported by yi-console"}}));
    }
    Ok(out)
}

fn handle_notification(st: &mut State, spec: &StartSpec, em: &Emitter, method: &str, params: &Value) {
    match method {
        "session/update" => {
            if agy_detached_update(st, params, agy_brain_dir) {
                if st.agy.watch.is_some() {
                    em.watch_active(true);
                }
            } else {
                qoder_orphan_touch(st, &params["update"]);
                qoder_wake_touch(st, em, &params["update"]);
                update_with(st, Some(spec.tool), &spec.cwd, spec.data_dir.as_deref(), em, &params["update"]);
            }
        }
        "_kiro.dev/commands/available" => em.commands(parse_kiro_commands(params, &spec.cwd)),
        "_kiro.dev/compaction/status" => compaction_status(st, em, &params["status"]["type"]),
        "_kiro.dev/session/update" => kiro_handle_session_update(st, em, &params["update"]),
        "_kiro.dev/metadata" => {
            if let Some(p) = params["contextUsagePercentage"].as_f64() {
                em.context(p);
            }
            for m in params["meteringUsage"].as_array().into_iter().flatten() {
                if m["unit"] == "credit" {
                    st.kiro.turn_credits += m["value"].as_f64().unwrap_or(0.0);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub(super) fn update(st: &mut State, em: &Emitter, u: &Value) {
    let tool = st.tool;
    let cwd = st.cwd.clone();
    let cfg = st.config_dir.clone();
    update_with(st, tool, &cwd, cfg.as_deref(), em, u);
}

fn update_with(
    st: &mut State,
    tool: Option<ToolKind>,
    cwd: &std::path::Path,
    config_dir: Option<&std::path::Path>,
    em: &Emitter,
    u: &Value,
) {
    match u["sessionUpdate"].as_str().unwrap_or("") {
        "config_option_update" if st.cursor.parameterized => apply_config_options(st, u),
        "config_option_update" if st.opencode.enabled => apply_opencode_config_update(st, em, u),
        "config_option_update" if st.generic.enabled => apply_generic_config_update(st, em, u),
        "config_option_update" => read_thought_level(st, u),
        "available_commands_update" => {
            let mut list: Vec<SlashCommand> = u["availableCommands"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| {
                    let meta = &c["_meta"];
                    let raw_desc = c["description"].as_str().unwrap_or("");
                    let mut kind = (meta["type"].as_str() == Some("skill")).then(|| "skill".to_string());
                    let mut scope = kind.as_ref().and_then(|_| {
                        meta["source"].as_str().map(|s| match s {
                            "project" => "repo".to_string(),
                            "bundled" => "system".to_string(),
                            other => other.to_string(),
                        })
                    });
                    if kind.is_none() && tool == Some(ToolKind::Cursor) {
                        if let Some(sc) = crate::skills::cursor_skill_scope(raw_desc) {
                            kind = Some("skill".to_string());
                            scope = Some(sc.to_string());
                        }
                    }
                    Some(SlashCommand {
                        name: c["name"].as_str()?.trim_start_matches('/').to_string(),
                        description: crate::util::truncate(raw_desc, 200),
                        hint: c["input"]["hint"].as_str().unwrap_or("").to_string(),
                        kind,
                        display_name: None,
                        scope,
                    })
                })
                .collect();
            if let Some(t) = tool {
                crate::skills::classify_commands(t, &mut list, cwd, config_dir);
            }
            em.commands(list);
        }
        "current_mode_update" if st.native_modes => {
            // Antigravity switched modes itself (Shift+Tab equivalents, leaving plan)
            if let Some(m) = u["currentModeId"].as_str() {
                st.native_mode = Some(m.to_string());
                let perm = match m {
                    "accept-edits" => "acceptEdits",
                    "auto" => "auto",
                    "plan" => "plan",
                    "default" if st.perm == "bypass" => "bypass",
                    "default" => "default",
                    other => other,
                };
                if perm != st.perm {
                    st.perm = perm.to_string();
                    em.permission_mode(&st.perm);
                }
            }
        }
        "current_mode_update" => {
            // The tool switched modes itself (e.g. leaving plan after planning)
            if let Some(m) = u["currentModeId"].as_str() {
                let plan = m.contains("plan");
                if plan != (st.perm == "plan") {
                    st.perm = if plan { "plan".into() } else { "default".into() };
                    em.permission_mode(&st.perm);
                }
            }
        }
        // Standard ACP context usage (CodeBuddy and Antigravity send it, with this turn's credit cost in cost.amount)
        "usage_update" => {
            if let (Some(used), Some(size)) = (u["used"].as_f64(), u["size"].as_f64().filter(|s| *s > 0.0)) {
                if used > 0.0 {
                    if st.agy.enabled {
                        st.agy.context_tokens = Some(used.round() as u64);
                    }
                    em.context(used / size * 100.0);
                }
            }
            if st.opencode.enabled {
                opencode_usage_update(st, u);
            } else if st.generic.enabled {
                generic_usage_update(st, u);
            } else if !st.loading && !st.agy.enabled && st.qoder.config_dir.is_none() {
                let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
                let is_credits = currency.is_empty()
                    || currency.eq_ignore_ascii_case("credit")
                    || currency.eq_ignore_ascii_case("credits");
                if is_credits {
                    if let Some(c) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) {
                        st.codebuddy.turn_credits += c;
                    }
                }
            }
        }
        "session_info_update" => {
            if let Some(t) = u["title"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
                em.title_if_empty(t);
            }
            if !u["_meta"]["kiro"].is_null() {
                kiro_handle_meta_steering(st, em, &u["_meta"]["kiro"]);
            }
        }
        "agent_message_chunk" => chunk(st, em, Seg::Agent, &content_text(&u["content"])),
        "agent_thought_chunk" => chunk(st, em, Seg::Thought, &content_text(&u["content"])),
        "user_message_chunk" => chunk(st, em, Seg::User, &content_text(&u["content"])),
        "tool_call" | "tool_call_update" => {
            flush(st, em);
            let id = u["toolCallId"].as_str().unwrap_or("").to_string();
            if st.muted() {
                if !id.is_empty() {
                    st.muted_tools.insert(id);
                }
                return;
            }
            if st.qoder.hidden.contains(&id) || st.muted_tools.contains(&id) || st.agy.replay_hidden.contains(&id) {
                return;
            }
            let known = st.tools.contains_key(&id);
            let mut t = st.tools.get(&id).cloned().unwrap_or_default();
            let before = (t.title.clone(), t.diffs.len(), t.input.clone());
            if let Some(title) = u["title"].as_str() {
                t.title = title.to_string();
            }
            if let Some(kind) = u["kind"].as_str().filter(|k| !k.is_empty()) {
                t.kind = kind.to_string();
            }
            if t.name.is_empty() {
                // Antigravity puts its tool name (run_command, write_file…) at the top level
                t.name = meta_tool_name(u)
                    .or(u["name"].as_str())
                    .or(u["kind"].as_str())
                    .unwrap_or("tool")
                    .to_string();
            }
            if !u["rawInput"].is_null() {
                t.input = u["rawInput"].clone();
            }
            if !known && st.agy.enabled && !st.loading && u["sessionUpdate"] == "tool_call" {
                if let Some(guard) = st.agy.replay.as_mut() {
                    let agy_name = if t.name == "other" || t.name.is_empty() { t.title.as_str() } else { t.name.as_str() };
                    if guard.consume_tool(agy_name, &t.input) {
                        if !id.is_empty() {
                            st.agy.replay_hidden.insert(id);
                        }
                        return;
                    }
                    // An unmatched new tool call means the live turn has started.
                    st.agy.replay = None;
                }
            }
            let is_agent = matches!(t.name.as_str(), "Agent" | "Task");
            if !known && !st.loading && !is_agent && !st.qoder.subagents.is_empty() {
                st.qoder.hidden.insert(id);
                return;
            }
            // Background subagents return at once, and the parent keeps talking while they run
            if is_agent && !t.done && !st.loading && t.input["run_in_background"] != json!(true) {
                st.qoder.subagents.insert(id.clone());
            }
            let mut texts = vec![];
            // An Antigravity command result was recognized (its output may be empty)
            let mut command_text = false;
            for c in u["content"].as_array().into_iter().flatten() {
                match c["type"].as_str().unwrap_or("") {
                    "diff" => {
                        let (old_text, new_text) = clean_diff_texts(
                            c["oldText"].as_str(),
                            c["newText"].as_str(),
                        );
                        let d = FileDiff {
                            path: c["path"].as_str().unwrap_or("").to_string(),
                            old_text,
                            new_text,
                            unified: None,
                        };
                        if !t.diffs.contains(&d) {
                            t.diffs.push(d);
                        }
                    }
                    "content" => {
                        let text = content_text(&c["content"]);
                        match antigravity_command_text(&text) {
                            Some(out) => {
                                command_text = true;
                                texts.push(out);
                            }
                            None => texts.push(text),
                        }
                    }
                    _ => {}
                }
            }
            let after = (t.title.clone(), t.diffs.len(), t.input.clone());
            if (u["sessionUpdate"] == "tool_call" && !known) || (!t.done && before != after) {
                em.event(EventBody::ToolCall {
                    id: id.clone(),
                    name: t.name.clone(),
                    title: t.title.clone(),
                    input: t.input.clone(),
                    diffs: t.diffs.clone(),
                });
            }
            if st.agy.enabled && !st.loading {
                let agy_tool = if t.name == "other" || t.name.is_empty() { t.title.as_str() } else { t.name.as_str() };
                if is_agy_subagent_tool(agy_tool, &t.input) {
                    let target = agy_recipient(&t.input).map(str::to_string);
                    if agy_tool.eq_ignore_ascii_case("send_message") {
                        if let Some(recip) = target.as_deref() {
                            st.agy.send_baselines
                                .entry(recip.to_string())
                                .or_insert_with(|| count_agy_transcript_steps(&agy_brain_dir(), recip));
                        }
                    }
                    let seq = st.agy.next_call_seq();
                    st.agy.pending_calls.insert(id.clone(), AgyPendingCall { seq, name: agy_tool.to_string(), target_subagent: target, desc: agy_task_desc(&t.input), input: t.input.clone() });
                } else if !t.done
                    && is_agy_bg_tool(agy_tool)
                    && !st.agy.open_bg_calls.iter().any(|(x, _)| x == &id)
                {
                    st.agy.open_bg_calls.push_back((id.clone(), agy_tool.to_string()));
                }
            }
            let status = u["status"].as_str().unwrap_or("");
            if (status == "completed" || status == "failed") && !t.done {
                t.done = true;
                st.qoder.subagents.remove(&id);
                let mut output = texts.join("\n");
                if output.is_empty() && !command_text && u["rawOutput"]["output"].is_string() {
                    let raw = u["rawOutput"]["output"].as_str().unwrap_or("");
                    match antigravity_command_text(raw) {
                        Some(out) => {
                            command_text = true;
                            output = out;
                        }
                        None => output = raw.to_string(),
                    }
                }
                if output.is_empty() && !command_text && !u["rawOutput"].is_null() {
                    output = raw_output_text(&crate::computer_use::display_value(&u["rawOutput"]));
                }
                let mut opencode_nonzero = false;
                if st.opencode.enabled {
                    if let Some(suffix) = opencode_exit_suffix(u) {
                        opencode_nonzero = true;
                        if !output.is_empty() && !output.ends_with('\n') {
                            output.push('\n');
                        }
                        output.push_str(&suffix);
                    }
                }
                // `agy acp` reports invoke_subagent / send_message completed immediately after spawning, with empty output,
                // and background run_command / schedule / run_workflow with a "Tool is running as a background task" notice.
                // Hold the ToolResult until the background work finishes and produces its real result.
                let agy_tool = if t.name == "other" || t.name.is_empty() { t.title.as_str() } else { t.name.as_str() };
                let bg_parsed = (st.agy.enabled
                    && !st.loading
                    && status == "completed"
                    && !command_text
                    && is_agy_bg_tool(agy_tool))
                    .then(|| parse_agy_bg_task(&output))
                    .flatten();
                let mut already_settled = false;
                if st.agy.enabled
                    && !st.loading
                    && bg_parsed.is_none()
                    && !command_text
                    && (output.is_empty() || output == "{}")
                    && is_agy_bg_tool(agy_tool)
                    && !st.agy.open_bg_calls.is_empty()
                {
                    poll_agy_prompt_bg(st, em);
                    already_settled = st.tools.get(&id).is_some_and(|existing| existing.done);
                }
                st.agy.open_bg_calls.retain(|(x, _)| x != &id);
                let mut defer_agy = already_settled
                    || (st.agy.enabled
                        && !st.loading
                        && status == "completed"
                        && output.is_empty()
                        && st.agy.pending_calls.contains_key(&id));
                if let Some(parsed) = bg_parsed {
                    let (kind, is_daemon, timer_cond, meta_desc) = agy_bg_meta(agy_tool, &t.input, &parsed.description);
                    if !is_daemon {
                        defer_agy = true;
                        if let Some(existing) = st.agy.bg_tasks.iter_mut().find(|b| b.id == parsed.id) {
                            if !existing.done {
                                existing.tc_id.get_or_insert_with(|| id.clone());
                            }
                        } else {
                            let desc = if !meta_desc.is_empty() { meta_desc } else { parsed.id.clone() };
                            st.agy.bg_tasks.push(AgyBgTask {
                                id: parsed.id,
                                kind,
                                description: desc,
                                started_at: now_ms(),
                                output_file: parsed.output_file,
                                tc_id: Some(id.clone()),
                                is_daemon: false,
                                timer_cond,
                                done: false,
                                announced: false,
                                result: None,
                                reported_at_step: None,
                            });
                            em.background_tasks(current_agy_tasks(st));
                        }
                    }
                } else if st.agy.enabled
                    && !st.loading
                    && (status == "failed" || status == "completed")
                    && (output.is_empty() || output == "{}")
                    && st
                        .agy.bg_tasks
                        .iter()
                        .chain(&st.agy.carry.bg_tasks)
                        .chain(st.agy.watch.as_ref().into_iter().flat_map(|w| w.bg_tasks.iter()))
                        .any(|b| !b.done && b.tc_id.as_deref() == Some(id.as_str()))
                {
                    defer_agy = true;
                }
                if !defer_agy {
                    st.agy.pending_calls.remove(&id);
                    for b in st.agy.bg_tasks.iter_mut().chain(st.agy.carry.bg_tasks.iter_mut()) {
                        if b.tc_id.as_deref() == Some(id.as_str()) {
                            b.tc_id = None;
                        }
                    }
                    em.event(EventBody::ToolResult {
                        id: id.clone(),
                        output: crate::util::truncate(&output, 64 * 1024),
                        is_error: status == "failed" || opencode_nonzero,
                    });
                }
            }
            st.tools.insert(id, t);
        }
        "plan" => {
            flush(st, em);
            if st.muted() {
                return;
            }
            if st.qoder.config_dir.as_ref().is_some_and(|dir| em.sync_qoder_plan(dir)) {
                return;
            }
            let entries = u["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| PlanEntry {
                    content: e["content"].as_str().unwrap_or("").to_string(),
                    status: e["status"].as_str().unwrap_or("pending").to_string(),
                })
                .collect();
            em.event(EventBody::Plan { entries, session_scoped: false });
        }
        _ => {}
    }
}
