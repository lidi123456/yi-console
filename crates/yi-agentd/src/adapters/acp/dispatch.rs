//! Generic ACP JSON-RPC 2.0 frame dispatcher.
//!
//! Routes incoming responses, requests, and notifications strictly through `AcpDialect`
//! hooks with zero concrete agent imports or tool-specific branches.

use super::dialect::AcpDialect;
use super::elicitation::{elicit_title, parse_elicitation, PendingElicit};
use super::{
    apply_mode_with_dialect, chunk_with_dialect, clean_diff_texts, content_text,
    fallback_to_new_session_with_dialect, flush_with_dialect, gateway_tool, is_auth_error,
    is_missing_session,
    meta_error, meta_tool_name, raw_output_text, Pending, Seg, State,
};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use serde_json::{json, Value};
use yi_proto::*;

/// Dispatches one parsed JSON-RPC frame from the ACP child process into response, request, or notification handlers.
pub(crate) fn handle_with_dialect(
    st: &mut State,
    spec: &StartSpec,
    v: &Value,
    em: &Emitter,
    dialect: &mut dyn AcpDialect,
) -> Result<Vec<Value>, String> {
    let method = v["method"].as_str();
    if method.is_none() {
        let Some(id) = v["id"].as_u64() else {
            return Ok(vec![]);
        };
        let kind = st.pending.remove(&id).unwrap_or(Pending::Other);
        if let Some(err) = v.get("error") {
            return handle_error(st, spec, em, id, kind, err, dialect);
        }
        return handle_result(st, spec, em, id, kind, &v["result"], dialect);
    }

    let method = method.unwrap_or("");
    let params = &v["params"];
    if !v["id"].is_null() {
        return handle_request(st, spec, v, method, params, em, dialect);
    }

    handle_notification(st, spec, em, method, params, dialect);
    Ok(vec![])
}

/// Settle any turn-end work held across in-flight `Pending::Steer` RPCs (both success and error paths).
fn settle_post_turn_steers(
    st: &mut State,
    em: &Emitter,
    out: &mut Vec<Value>,
    dialect: &mut dyn AcpDialect,
) {
    if st.prompting {
        return;
    }
    if !st.steers.is_empty() || st.pending.values().any(|p| matches!(p, Pending::Steer)) {
        return;
    }
    if dialect.settle_post_turn_steers(st, em, out) {
        return;
    }
    if !st.queue.is_empty() {
        // Fallback or later-queued prompt continues immediately via `take_queued_prompt`:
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
    dialect: &mut dyn AcpDialect,
) -> Result<Vec<Value>, String> {
    fn non_empty(v: &Value) -> Option<&str> {
        v.as_str().map(str::trim).filter(|s| !s.is_empty())
    }
    let mut out = vec![];
    let msg = non_empty(&err["data"]["details"])
        .or_else(|| non_empty(&err["data"]["message"]))
        .or_else(|| non_empty(&err["data"]))
        .or_else(|| non_empty(&err["message"]))
        .unwrap_or("ACP error")
        .to_string();
    if matches!(kind, Pending::Load) {
        if let Some(explained) = dialect.format_load_error(spec, &msg) {
            return Err(explained);
        }
    }
    if dialect.on_error_intercept(st, em, kind, &msg) {
        return Ok(out);
    }
    match kind {
        Pending::Resume if !is_auth_error(&msg) => dialect.on_resume_error(st, spec, em, &msg),
        Pending::Load
            if is_missing_session(&msg)
                || dialect.is_missing_session_error(&msg)
                || (spec.account_handoff.is_some() && !is_auth_error(&msg)) =>
        {
            let mcp = dialect.filter_mcp_servers(st, spec, em);
            out.push(fallback_to_new_session_with_dialect(
                st, spec, em, mcp, false, dialect,
            ));
            Ok(out)
        }
        Pending::Session | Pending::Load | Pending::Resume
            if dialect.allow_auto_authenticate_on_error(spec)
                && !st.auth_tried
                && st.auth_method.is_some() =>
        {
            st.auth_tried = true;
            let mid = st.auth_method.clone().unwrap_or_default();
            out.push(st.req(Pending::Auth, "authenticate", json!({"methodId": mid})));
            Ok(out)
        }
        Pending::Auth | Pending::Session | Pending::Load | Pending::Resume | Pending::Init => {
            Err(dialect.format_auth_error(st, spec, &msg))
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
                em.event(EventBody::error(dialect.format_auth_error(st, spec, &msg)));
                dialect.on_concurrent_prompt_error(st);
                return Ok(out);
            }
            st.prompting = false;
            dialect.on_prompt_final_error_cleanup();
            st.clear_queue();
            st.steers.clear();
            st.deferred_steers.clear();
            st.deferred_turn_end = None;
            dialect.on_end_subagents();
            flush_with_dialect(st, em, dialect);
            dialect.on_prompt_error(st, em, &mut out);
            em.event(EventBody::error(dialect.format_auth_error(st, spec, &msg)));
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
            dialect.on_steer_error(st, id);
            settle_post_turn_steers(st, em, &mut out, dialect);
            Ok(out)
        }
        Pending::SteerClear => {
            dialect.on_steer_clear_settled();
            Ok(out)
        }
        Pending::SetModel => {
            let target = st.switching.take().unwrap_or_default();
            if let Some(retry) =
                dialect.on_set_model_error_fallback(st, err["code"].as_i64(), &target)
            {
                out.push(retry);
                return Ok(out);
            }
            // The user picked again meanwhile: that pick goes next and decides the model
            if st.queued_model.is_some() {
                return Ok(out);
            }
            dialect.on_model_switch_error(st, em);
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
            dialect.on_set_effort_error(st, em, msg);
            Ok(out)
        }
        Pending::SetConfig => {
            dialect.on_set_config_error(st, em, &msg);
            Ok(out)
        }
        Pending::Other => {
            let _ = dialect.on_other_rpc_settled(st, em, id);
            Ok(out)
        }
        Pending::PostWatchSync => Ok(out),
    }
}

fn handle_result(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    id: u64,
    kind: Pending,
    r: &Value,
    dialect: &mut dyn AcpDialect,
) -> Result<Vec<Value>, String> {
    let mut out = vec![];
    match kind {
        Pending::Init => {
            let http_mcp_ok = r["agentCapabilities"]["mcpCapabilities"]["http"] == true;
            if dialect.strict_http_mcp()
                && spec.mcp_servers.iter().any(|server| server["type"] == "http")
                && !http_mcp_ok
            {
                return Err(
                    "This tool does not advertise HTTP MCP support; use stdio or change its tool scope"
                        .into(),
                );
            }
            st.image_ok = r["agentCapabilities"]["promptCapabilities"]["image"]
                .as_bool()
                .unwrap_or(false);
            st.can_resume = r["agentCapabilities"]["sessionCapabilities"]["resume"].is_object();
            dialect.on_init_result(st, r, http_mcp_ok);
            // If an explicit auth_method is selected for the session, authenticate upfront before session/new.
            if let Some(explicit) = &spec.auth_method {
                st.auth_method = Some(explicit.clone());
                st.auth_tried = true;
                out.push(st.req(Pending::Auth, "authenticate", json!({"methodId": explicit})));
            } else {
                st.auth_method = r["authMethods"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|m| m["id"].as_str())
                    .filter(|_| dialect.allow_implicit_auth_method())
                    .map(str::to_string);
                out.push(dialect.open_session_request(st, spec, em));
            }
        }
        Pending::Auth => out.push(dialect.open_session_request(st, spec, em)),
        Pending::Session | Pending::Load | Pending::Resume => {
            dialect.on_session_result_begin(st, kind);
            if let Some(sid) = r["sessionId"].as_str() {
                st.session_id = Some(sid.to_string());
                em.external_id(sid);
            } else if let (true, Some(sid)) = (st.resumed, &spec.resume) {
                st.session_id = Some(sid.clone());
            }
            flush_with_dialect(st, em, dialect);
            st.loading = false;
            dialect.on_session_result_ready(st, kind);
            if st.resumed {
                if let Some(p) = dialect.read_context_usage(st) {
                    em.context(p);
                }
            }
            let is_new = kind == Pending::Session;
            dialect.on_session_ready_usage(st, em, is_new);
            dialect.on_session_models(st, spec, em, r, is_new, &mut out);
            let modes = r["modes"]["availableModes"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !(modes.is_empty() && dialect.on_session_modes_fallback(st, r)) {
                dialect.on_session_modes_reset();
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
                if let Some(m) = apply_mode_with_dialect(st, dialect, false) {
                    out.push(m);
                }
            }
            if !dialect.on_session_result_finish(st, spec, em) && st.queue.is_empty() {
                em.status(SessionStatus::Idle, None);
            }
        }
        Pending::Prompt => {
            if let Some(intercepted) = dialect.on_prompt_result_intercept(st, spec, em, r) {
                out.extend(intercepted);
                return Ok(out);
            }
            st.concurrent_prompts.remove(&id);
            let more_prompts = st.pending.values().any(|p| matches!(p, Pending::Prompt));
            if more_prompts {
                // Earlier concurrent prompt finished/yielded while a newer `session/prompt` is still active:
                // settle its incremental usage/errors only, keeping active turn state alive for the latest prompt.
                flush_with_dialect(st, em, dialect);
                if let Some(msg) = meta_error(r) {
                    em.event(EventBody::error(dialect.format_auth_error(st, spec, &msg)));
                }
                dialect.on_concurrent_prompt_done(st, em, r);
                return Ok(out);
            }
            dialect.on_prompt_before_flush(st, em);
            flush_with_dialect(st, em, dialect);
            let meta_err = meta_error(r);
            if let Some(msg) = meta_err.as_ref() {
                em.event(EventBody::error(dialect.format_auth_error(st, spec, msg)));
            }
            if let Some(p) = dialect.read_context_usage(st) {
                em.context(p);
            }
            let limit_left = dialect.check_turn_limit_ms(st);
            if let Some(left) = limit_left {
                let limit = if left <= 5 * 3_600_000 {
                    "five_hour"
                } else {
                    "seven_day"
                };
                em.event(crate::adapters::limit_hit(
                    Some(crate::util::now_ms() + left),
                    Some(limit.into()),
                ));
            }
            let stop_reason = r["stopReason"].as_str().map(str::to_string);
            dialect.on_prompt_done_usage(st, spec, em, r);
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
            if dialect.on_prompt_done_post(
                st,
                spec,
                em,
                &stop_reason,
                meta_err.is_some(),
                limit_left.is_some(),
                aborted,
                &mut out,
            ) {
                return Ok(out);
            }
            st.prompting = false;
            dialect.on_end_subagents();
            let steer_in_flight =
                !st.steers.is_empty() || st.pending.values().any(|p| matches!(p, Pending::Steer));
            if aborted {
                st.steers.clear();
                st.deferred_turn_end = None;
                dialect.on_prompt_aborted(st, &mut out);
                em.event(EventBody::TurnEnd {
                    stop_reason,
                    model: None,
                });
            } else if steer_in_flight {
                st.deferred_turn_end = Some(stop_reason);
            } else if dialect.on_prompt_post_turn_steers(st, em, stop_reason.clone(), &mut out) {
                // Handled by dialect (e.g. recovering uninjected buffered steers).
            } else if !st.queue.is_empty() {
                // Fallback steer prompts wait in `st.queue`: keep the turn open so `take_queued_prompt`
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
                if r["steered"].as_bool() != Some(true) {
                    st.insert_queued(seq, prompt);
                }
            } else {
                dialect.on_steer_result(st, id, r);
            }
            settle_post_turn_steers(st, em, &mut out, dialect);
        }
        Pending::SteerClear => {
            dialect.on_steer_clear_settled();
        }
        Pending::SetModel => {
            let switched = st.switching.take();
            if let Some(m) = switched.as_ref() {
                st.model_current = Some(m.clone());
                dialect.on_model_switch_pre_replace(st, em, m, r);
                if st.queued_model.is_none() {
                    em.model_replaced(m, m);
                }
            }
            dialect.on_model_switch_done(st, em, switched.as_deref().unwrap_or(""), r);
        }
        Pending::SetConfig => {
            dialect.on_set_config_result(st, em, r);
        }
        Pending::SetEffort => {
            dialect.on_set_effort_result(st, em, r);
        }
        Pending::PostWatchSync => {
            dialect.on_post_watch_sync_result();
        }
        Pending::Other => {
            let _ = dialect.on_other_rpc_settled(st, em, id);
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
    dialect: &mut dyn AcpDialect,
) -> Result<Vec<Value>, String> {
    let mut out = vec![];
    if method == "session/request_permission" {
        dialect.on_permission_pre();
        flush_with_dialect(st, em, dialect);
        let rid = v["id"].to_string();
        let tc = &params["toolCall"];
        let tc_id = tc["toolCallId"].as_str().unwrap_or("");
        let known = st.tools.get(tc_id).cloned().unwrap_or_default();
        let req_kind = tc["kind"]
            .as_str()
            .filter(|k| !k.is_empty())
            .or((!known.kind.is_empty()).then_some(known.kind.as_str()));
        let req_name = dialect
            .resolve_tool_name(tc)
            .or_else(|| meta_tool_name(tc))
            .or(tc["name"].as_str())
            .filter(|n| !n.is_empty() && !matches!(*n, "tool" | "other"))
            .unwrap_or(known.name.as_str());
        let title = tc["title"]
            .as_str()
            .map(str::to_string)
            .unwrap_or(known.title.clone());
        let mcp_name = dialect.resolve_permission_mcp_name(params);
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
        // Questions arriving via `request_permission` with an `interaction_` id must never be auto-answered
        let question = tc_id.starts_with("interaction_");
        if !question && (st.perm == "bypass" || (st.perm == "acceptEdits" && is_edit)) {
            // Prefer "allow once" to avoid switching the agent's own permission mode
            let once = options.iter().find(|o| o.kind == "allow_once");
            if let Some(o) = once.or_else(|| options.iter().find(|o| o.kind.starts_with("allow"))) {
                out.push(json!({"jsonrpc":"2.0","id":v["id"],
                    "result":{"outcome":{"outcome":"selected","optionId":o.id}}}));
                return Ok(out);
            }
        }
        // Built-in gateway MCP tool calls: the gateway enforces role, plan mode, write policy and secret checks.
        if !question && known.diffs.is_empty() {
            if let Some(name) = gateway_tool(guard_name, req_kind, &title, &tc["rawInput"]) {
                if em.browser_tool_allowed(&name)
                    || ((name == "mcp__yi_computer_use__desktop_guide"
                        || name == "mcp__yi_computer_use__desktop_observe")
                        && em.desktop_tool_allowed(&name))
                    || em.memory_tool_allowed(&name)
                    || em.session_tool_allowed(&name)
                    || em.review_tool_allowed(&name)
                    || em.console_tool_allowed(&name)
                    || em.bot_tool_allowed(&name)
                {
                    if let Some(o) = options
                        .iter()
                        .find(|o| o.kind == "allow_once")
                        .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
                    {
                        out.push(json!({"jsonrpc":"2.0","id":v["id"],
                            "result":{"outcome":{"outcome":"selected","optionId":o.id}}}));
                        return Ok(out);
                    }
                }
            }
        }
        st.perms.insert(rid.clone(), v["id"].clone());
        dialect.on_permission_queued(st, em, params);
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
    } else if method == "elicitation/create" {
        dialect.on_permission_pre();
        flush_with_dialect(st, em, dialect);
        let tc_id = params["toolCallId"].as_str().unwrap_or("");
        let fallback_input = (!tc_id.is_empty())
            .then(|| st.tools.get(tc_id).map(|t| &t.input))
            .flatten();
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
            st.elicits.insert(
                rid.clone(),
                PendingElicit {
                    rpc_id: v["id"].clone(),
                    fields,
                },
            );
            dialect.on_permission_queued(st, em, params);
            let agent_name = if !spec.display_name.trim().is_empty() {
                spec.display_name.as_str()
            } else {
                spec.acp_agent_name.as_deref().unwrap_or("ACP")
            };
            let (title, title_detail) = elicit_title(agent_name, params["message"].as_str());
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
    } else if let Some(resp) = dialect.on_custom_request(st, spec, em, &v["id"], method, params) {
        out.extend(resp);
    } else {
        out.push(json!({"jsonrpc":"2.0","id":v["id"],
            "error":{"code":-32601,"message":"not supported by yi-console"}}));
    }
    Ok(out)
}

fn handle_notification(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    method: &str,
    params: &Value,
    dialect: &mut dyn AcpDialect,
) {
    match method {
        "session/update" => {
            if !dialect.on_session_update_pre(st, em, params) {
                let agent = spec
                    .agent
                    .clone()
                    .or_else(|| AgentId::from_tool_kind(spec.tool, spec.acp_agent_id.as_deref()));
                update_with(
                    st,
                    agent.as_ref(),
                    &spec.cwd,
                    spec.data_dir.as_deref(),
                    em,
                    &params["update"],
                    dialect,
                );
            }
        }
        _ => dialect.on_custom_notification(st, spec, em, method, params),
    }
}

/// Parse an ACP `available_commands_update` payload into `SlashCommand` entries.
/// Runs `classify_skill` on each raw command object BEFORE truncating `description` to 200 chars
/// so metadata fields and suffix tags (e.g. `(project skill)`) are never clipped prior to
/// classification.
pub(crate) fn parse_available_commands<F>(u: &Value, classify_skill: F) -> Vec<SlashCommand>
where
    F: Fn(&Value) -> Option<&'static str>,
{
    u["availableCommands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let meta = &c["_meta"];
            let raw_desc = c["description"].as_str().unwrap_or("");
            let mut kind =
                (meta["type"].as_str() == Some("skill")).then(|| "skill".to_string());
            let mut scope = kind.as_ref().and_then(|_| {
                meta["source"].as_str().map(|s| match s {
                    "project" => "repo".to_string(),
                    "bundled" => "system".to_string(),
                    other => other.to_string(),
                })
            });
            if kind.is_none() {
                if let Some(sc) = classify_skill(c) {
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
        .collect()
}

pub(super) fn update_with(
    st: &mut State,
    agent: Option<&AgentId>,
    cwd: &std::path::Path,
    config_dir: Option<&std::path::Path>,
    em: &Emitter,
    u: &Value,
    dialect: &mut dyn AcpDialect,
) {
    match u["sessionUpdate"].as_str().unwrap_or("") {
        "config_option_update" => dialect.on_config_option_update(st, em, u),
        "available_commands_update" => {
            let mut list =
                parse_available_commands(u, |cmd| dialect.classify_command_skill(cmd, cwd));
            if let Some(a) = agent {
                crate::skills::classify_commands(a, &mut list, cwd, config_dir);
            }
            em.commands(list);
        }
        "current_mode_update" if st.native_modes => {
            if let Some(m) = u["currentModeId"].as_str() {
                st.native_mode = Some(m.to_string());
                let perm = dialect.unmap_native_mode(m, &st.perm);
                if perm != st.perm {
                    st.perm = perm.to_string();
                    em.permission_mode(&st.perm);
                }
            }
        }
        "current_mode_update" => {
            if let Some(m) = u["currentModeId"].as_str() {
                let plan = m.contains("plan");
                if plan != (st.perm == "plan") {
                    st.perm = if plan { "plan".into() } else { "default".into() };
                    em.permission_mode(&st.perm);
                }
            }
        }
        "usage_update" => {
            let mut used_val = None;
            if let (Some(used), Some(size)) = (
                u["used"].as_f64(),
                u["size"].as_f64().filter(|s| *s > 0.0),
            ) {
                if used > 0.0 {
                    used_val = Some(used);
                    em.context(used / size * 100.0);
                }
            }
            dialect.on_usage_update(st, u, used_val);
        }
        "session_info_update" => {
            if let Some(t) = u["title"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
                em.title_if_empty(t);
            }
            dialect.on_session_info_update(st, em, u);
        }
        "agent_message_chunk" => chunk_with_dialect(st, em, dialect, Seg::Agent, &content_text(&u["content"])),
        "agent_thought_chunk" => chunk_with_dialect(st, em, dialect, Seg::Thought, &content_text(&u["content"])),
        "user_message_chunk" => chunk_with_dialect(st, em, dialect, Seg::User, &content_text(&u["content"])),
        "tool_call" | "tool_call_update" => {
            flush_with_dialect(st, em, dialect);
            let id = u["toolCallId"].as_str().unwrap_or("").to_string();
            if st.muted() {
                if !id.is_empty() {
                    st.muted_tools.insert(id);
                }
                return;
            }
            if st.muted_tools.contains(&id) || dialect.is_tool_call_hidden(&id) {
                return;
            }
            let known = st.tools.contains_key(&id);
            let mut t = st.tools.get(&id).cloned().unwrap_or_default();
            let before = (t.name.clone(), t.title.clone(), t.diffs.len(), t.input.clone());
            if let Some(title) = u["title"].as_str() {
                t.title = title.to_string();
            }
            if let Some(kind) = u["kind"].as_str().filter(|k| !k.is_empty()) {
                t.kind = kind.to_string();
            }
            if t.name.is_empty() || matches!(t.name.as_str(), "tool" | "other") {
                if let Some(resolved) = dialect
                    .resolve_tool_name(u)
                    .or_else(|| meta_tool_name(u))
                    .or(u["name"].as_str())
                    .filter(|n| !n.is_empty())
                {
                    t.name = resolved.to_string();
                } else if t.name.is_empty() {
                    t.name = u["kind"].as_str().unwrap_or("tool").to_string();
                }
            }
            if !u["rawInput"].is_null() {
                t.input = u["rawInput"].clone();
            }
            if !dialect.on_tool_call_filter(st, known, &id, u, &t) {
                return;
            }
            let mut texts = vec![];
            let mut command_text = false;
            for c in u["content"].as_array().into_iter().flatten() {
                match c["type"].as_str().unwrap_or("") {
                    "diff" => {
                        let (old_text, new_text) =
                            clean_diff_texts(c["oldText"].as_str(), c["newText"].as_str());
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
                        match dialect.format_command_text(&text) {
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
            let after = (t.name.clone(), t.title.clone(), t.diffs.len(), t.input.clone());
            if (u["sessionUpdate"] == "tool_call" && !known) || (!t.done && before != after) {
                em.event(EventBody::ToolCall {
                    id: id.clone(),
                    name: t.name.clone(),
                    title: t.title.clone(),
                    input: t.input.clone(),
                    diffs: t.diffs.clone(),
                });
            }
            dialect.on_tool_call_emitted(st, &id, &t);
            let status = u["status"].as_str().unwrap_or("");
            if (status == "completed" || status == "failed") && !t.done {
                t.done = true;
                let mut output = texts.join("\n");
                if output.is_empty() && !command_text && u["rawOutput"]["output"].is_string() {
                    let raw = u["rawOutput"]["output"].as_str().unwrap_or("");
                    match dialect.format_command_text(raw) {
                        Some(out) => {
                            command_text = true;
                            output = out;
                        }
                        None => output = raw.to_string(),
                    }
                }
                if output.is_empty() && !command_text && !u["rawOutput"].is_null() {
                    output = raw_output_text(
                        &crate::computer_use::display_value(&u["rawOutput"]),
                        dialect,
                    );
                }
                let mut is_error = status == "failed";
                let deferred = dialect.on_tool_call_done(
                    st,
                    em,
                    &id,
                    status,
                    command_text,
                    u,
                    &t,
                    &mut output,
                    &mut is_error,
                );
                if !deferred {
                    em.event(EventBody::ToolResult {
                        id: id.clone(),
                        output: crate::util::truncate(&output, 64 * 1024),
                        is_error,
                    });
                }
            }
            st.tools.insert(id, t);
        }
        "plan" => {
            flush_with_dialect(st, em, dialect);
            if st.muted() {
                return;
            }
            if dialect.on_plan_update(em) {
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
            em.event(EventBody::Plan {
                entries,
                session_scoped: false,
            });
        }
        _ => {}
    }
}
