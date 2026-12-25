//! `review` domain for `yi_console` (cross-tool AI code reviews & persisted findings).

use super::{blocking_val, latest_assistant_reply_after, CallCtx};
use crate::capabilities::{CallerContext, CancelToken};
use crate::hub::Hub;
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy};
use crate::review_service::{self, ReviewTarget, StartReviewInput};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use yi_proto::{AgentId, ExternalMcpTier, SessionInfo, SessionStatus};

pub const NAME: &str = "review";
pub const SUMMARY: &str = "Orchestrate cross-tool AI code reviews, inspect findings, discuss follow-ups, and sync dispositions.";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller = ctx.caller;
    match act.name {
        "scope" => {
            let Some(sess) = caller.session().cloned() else {
                return tool_error("`review.scope` is only available inside code review side chats");
            };
            blocking_val(move || crate::review_mcp::call_with_session(&sess, "review_scope", &args)).await
        }
        "diff" => {
            let Some(sess) = caller.session().cloned() else {
                return tool_error("`review.diff` is only available inside code review side chats");
            };
            blocking_val(move || crate::review_mcp::call_with_session(&sess, "review_diff", &args)).await
        }
        "submit_findings" => {
            let Some(sess) = caller.session() else {
                return tool_error("`review.submit_findings` is only available inside code review side chats");
            };
            let (h, sid, a) = (hub.clone(), sess.id.clone(), args);
            blocking_val(move || call_review_submit_findings(&h, &sid, act, &a)).await
        }
        "list" => {
            let (h, c, a) = (hub.clone(), caller.clone(), args);
            blocking_val(move || call_review_list(&h, &c, &a)).await
        }
        "findings" => {
            let (h, c, a) = (hub.clone(), caller.clone(), args);
            blocking_val(move || call_review_findings(&h, &c, &a)).await
        }
        "start" => call_review_start(hub, caller, ctx.cancel, act, &args).await,
        "follow_up" => call_review_follow_up(hub, caller, ctx.cancel, act, &args).await,
        "resolve" => {
            let (h, c, a) = (hub.clone(), caller.clone(), args);
            blocking_val(move || call_review_resolve(&h, &c, act, &a)).await
        }
        "rerun" => call_review_rerun(hub, caller, ctx.cancel, act, &args).await,
        _ => tool_error(&format!("Unknown action: {NAME}.{}", act.name)),
    }
}

/// Resolve an optional parent session for external review commands (`args["parentSessionId"]` or bound session).
fn resolve_review_parent(
    hub: &Hub,
    caller: &CallerContext,
    args: &Value,
    write: bool,
) -> Result<Option<SessionInfo>> {
    match caller {
        CallerContext::Session { session, .. } => Ok(Some((**session).clone())),
        CallerContext::External(ext) => {
            let explicit = args["parentSessionId"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let target_id = explicit.or(ext.anchor_session_id.as_deref());
            let Some(sid) = target_id else {
                return Ok(None);
            };
            let info = hub
                .info(sid)
                .map_err(|_| anyhow!("Parent session not found: {sid}"))?;
            caller
                .check_session_access(hub, &info, write)
                .map_err(|msg| anyhow!(msg))?;
            Ok(Some(info))
        }
    }
}

fn call_review_submit_findings(
    hub: &Hub,
    caller_sid: &str,
    act: &ActionDef,
    args: &Value,
) -> Value {
    let prose = args["prose"].as_str().unwrap_or("");
    let Some(findings) = args["findings"].as_array() else {
        return fq_schema_error("review", act, "Missing required `findings` array (pass [] when no issues found).");
    };
    match review_service::submit_findings(hub, caller_sid, prose, findings) {
        Ok(res) => {
            let cnt = res["count"].as_u64().unwrap_or(0);
            let round = res["round"].as_u64().unwrap_or(1);
            tool_ok(
                &format!("Recorded {cnt} structured code review finding(s) for round {round}."),
                res,
            )
        }
        Err(e) => tool_error(&e.to_string()),
    }
}

fn call_review_list(hub: &Hub, caller: &CallerContext, args: &Value) -> Value {
    let parent = match resolve_review_parent(hub, caller, args, false) {
        Ok(p) => p,
        Err(e) => return tool_error(&e.to_string()),
    };
    let mut reviews: Vec<SessionInfo> = if let Some(ref p) = parent {
        hub.list()
            .into_iter()
            .filter(|s| s.parent_id.as_deref() == Some(p.id.as_str()) && s.review.is_some())
            .collect()
    } else if caller.is_external() {
        hub.list()
            .into_iter()
            .filter(|s| s.review.is_some() && caller.can_access_session(hub, s))
            .collect()
    } else {
        Vec::new()
    };
    reviews.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let parent_id = parent.as_ref().map(|p| p.id.as_str());
    if reviews.is_empty() {
        return tool_ok(
            "No AI code reviews have been started yet. Call `yi_call({\"action\":\"review.start\",\"args\":{\"scope\":\"uncommitted\"}})` to launch one.",
            json!({"parentSessionId": parent_id, "reviews": []}),
        );
    }
    let header_scope = parent_id
        .map(|id| format!("for session {id}"))
        .unwrap_or_else(|| "visible to this principal".to_string());
    let mut text = format!("AI code reviews {header_scope} ({} total):\n", reviews.len());
    let mut rows = Vec::with_capacity(reviews.len());
    for r in &reviews {
        let snap_json = review_service::get_review_snapshot(hub, &r.id)
            .ok()
            .map(|s| review_service::snapshot_to_json(&s));
        let counts = snap_json
            .as_ref()
            .map(|v| v["counts"].clone())
            .unwrap_or_else(|| json!({"total": 0, "high": 0, "medium": 0, "low": 0, "open": 0, "adopted": 0, "dismissed": 0}));
        let round = snap_json.as_ref().and_then(|v| v["round"].as_u64()).unwrap_or(0);
        let label = r
            .review
            .as_ref()
            .and_then(|m| m.scope_label.as_deref())
            .unwrap_or("uncommitted");
        text.push_str(&format!(
            "- id={} tool={} status={:?} scope=\"{label}\" round={round} findings={} (high={}, medium={}, low={}, open={}, adopted={}, dismissed={})\n",
            r.id,
            r.tool.as_str(),
            r.status,
            counts["total"].as_u64().unwrap_or(0),
            counts["high"].as_u64().unwrap_or(0),
            counts["medium"].as_u64().unwrap_or(0),
            counts["low"].as_u64().unwrap_or(0),
            counts["open"].as_u64().unwrap_or(0),
            counts["adopted"].as_u64().unwrap_or(0),
            counts["dismissed"].as_u64().unwrap_or(0),
        ));
        rows.push(json!({
            "sessionId": r.id,
            "parentSessionId": r.parent_id,
            "title": r.title,
            "agent": r.session_kind_str(),
            "tool": r.tool.as_str(),
            "model": r.model,
            "status": r.status,
            "scopeLabel": label,
            "round": round,
            "counts": counts,
            "createdAt": r.created_at,
            "updatedAt": r.updated_at,
        }));
    }
    tool_ok(&text, json!({"parentSessionId": parent_id, "reviews": rows}))
}

fn find_child_review_id(
    hub: &Hub,
    caller: &CallerContext,
    args: &Value,
    write: bool,
) -> Result<String> {
    let explicit = args["reviewSessionId"]
        .as_str()
        .or_else(|| args["sessionId"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match caller {
        CallerContext::Session { session, .. } => {
            if let Some(sid) = explicit {
                let info = hub.info(sid)?;
                if info.review.is_none() || info.parent_id.as_deref() != Some(session.id.as_str()) {
                    bail!("Session {sid} is not a code review side chat belonging to the current session");
                }
                return Ok(info.id);
            }
            let mut reviews: Vec<SessionInfo> = hub
                .list()
                .into_iter()
                .filter(|s| s.parent_id.as_deref() == Some(session.id.as_str()) && s.review.is_some())
                .collect();
            reviews.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            reviews
                .into_iter()
                .next()
                .map(|s| s.id)
                .ok_or_else(|| anyhow!("This session has no code review side chats yet; call review.start first"))
        }
        CallerContext::External(_) => {
            if let Some(sid) = explicit {
                let info = hub.info(sid)?;
                if info.review.is_none() {
                    bail!("Session {sid} is not a code review side chat");
                }
                caller
                    .check_session_access(hub, &info, write)
                    .map_err(|msg| anyhow!(msg))?;
                return Ok(info.id);
            }
            let Some(parent) = resolve_review_parent(hub, caller, args, write)? else {
                bail!("External callers must specify `reviewSessionId` or `parentSessionId` (or bind `--session`)");
            };
            let mut reviews: Vec<SessionInfo> = hub
                .list()
                .into_iter()
                .filter(|s| s.parent_id.as_deref() == Some(parent.id.as_str()) && s.review.is_some())
                .filter(|s| caller.check_session_access(hub, s, write).is_ok())
                .collect();
            reviews.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            reviews
                .into_iter()
                .next()
                .map(|s| s.id)
                .ok_or_else(|| anyhow!("Parent session {} has no accessible code review side chats yet", parent.id))
        }
    }
}

fn call_review_findings(hub: &Hub, caller: &CallerContext, args: &Value) -> Value {
    let review_sid = match find_child_review_id(hub, caller, args, false) {
        Ok(id) => id,
        Err(e) => return tool_error(&e.to_string()),
    };
    let snap = match review_service::get_review_snapshot(hub, &review_sid) {
        Ok(s) => s,
        Err(e) => return tool_error(&e.to_string()),
    };
    let payload = review_service::snapshot_to_json(&snap);
    let mut text = format!(
        "Review {} (tool={}, status={:?}, round={})\n",
        snap.session_id,
        snap.tool.as_str(),
        snap.status,
        snap.round
    );
    if !snap.prose.is_empty() {
        text.push_str(&format!("\nSummary:\n{}\n", snap.prose));
    }
    if snap.findings.is_empty() {
        if matches!(snap.status, SessionStatus::Starting | SessionStatus::Running) {
            text.push_str("\n(Review is still in progress; check again once settled.)\n");
        } else {
            text.push_str("\n(No structured findings reported.)\n");
        }
    } else {
        text.push_str(&format!("\nFindings ({}):\n", snap.findings.len()));
        for f in &snap.findings {
            let disp = snap.dispositions.get(&f.id);
            let st = disp.map(|d| d.status.as_str()).unwrap_or("open");
            let loc = match (f.file.as_deref(), f.line) {
                (Some(file), Some(line)) => format!(" ({file}:{line})"),
                (Some(file), None) => format!(" ({file})"),
                _ => String::new(),
            };
            text.push_str(&format!(
                "- [{}][{}][{}] {}{loc}\n  {}\n",
                f.id, f.severity, st, f.title, f.summary
            ));
            if let Some(sug) = f.suggestion.as_deref() {
                text.push_str(&format!("  Suggestion: {sug}\n"));
            }
            if let Some(d) = disp.filter(|d| !d.note.is_empty()) {
                text.push_str(&format!("  Note ({}): {}\n", d.updated_by, d.note));
            }
        }
    }
    tool_ok(&text, payload)
}

async fn call_review_start(
    hub: &Arc<Hub>,
    caller: &CallerContext,
    cancel: &CancelToken,
    act: &ActionDef,
    args: &Value,
) -> Value {
    let parent = match resolve_review_parent(hub, caller, args, true) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return tool_error(
                "External `review.start` requires an explicit authorized AI `parentSessionId` (or `--session <id>`).",
            );
        }
        Err(e) => return tool_error(&e.to_string()),
    };
    if parent.agent_id().is_none() {
        return tool_error(&format!(
            "Target parent session `{}` is not an AI session; code reviews require an AI parent session",
            parent.id
        ));
    }

    let has_agent_or_tool = args["agent"].as_str().map(str::trim).is_some_and(|s| !s.is_empty())
        || args["tool"].as_str().map(str::trim).is_some_and(|s| !s.is_empty());
    let raw_acp_id = args["acpAgentId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let review_target = if has_agent_or_tool {
        match super::session::resolve_target_agent(args) {
            Ok(resolved) => Some(match resolved.kind {
                super::session::TargetKind::Agent(id) => ReviewTarget::Agent(id),
                super::session::TargetKind::BareAcp => ReviewTarget::AnyCustomAcp,
                super::session::TargetKind::NonAi(k) => {
                    ReviewTarget::Unsupported(k.as_str().to_string())
                }
            }),
            Err(msg) => return fq_schema_error("review", act, &msg),
        }
    } else if let Some(acp) = raw_acp_id {
        match AgentId::custom_acp(&acp) {
            Ok(id) => Some(ReviewTarget::Agent(id)),
            Err(_) => {
                return fq_schema_error("review", act, &format!("Unsupported custom ACP agent `{acp}`."));
            }
        }
    } else {
        None
    };
    // Enforce the stricter of parent session's permission mode and external principal's delegation cap.
    let parent_perm = parent.permission_mode.as_deref().unwrap_or("default");
    let caller_cap = caller.max_delegated_permission_mode();
    let effective_ceiling = if super::session::perm_rank(caller_cap).unwrap_or(1)
        < super::session::perm_rank(parent_perm).unwrap_or(1)
    {
        caller_cap
    } else {
        parent_perm
    };
    let target_agent_id = match review_target.as_ref() {
        Some(ReviewTarget::Agent(id)) => Some(id),
        _ => None,
    };
    let permission_mode = match super::session::validate_child_permission_mode(
        hub,
        effective_ceiling,
        target_agent_id,
        args["permissionMode"].as_str(),
    ) {
        Ok(m) => m,
        Err(err) => return err,
    };
    let str_vec = |k: &str| -> Vec<String> {
        args[k]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let input = StartReviewInput {
        parent_session_id: parent.id.clone(),
        scope: args["scope"].as_str().map(str::to_string),
        uncommitted_filter: args["uncommittedFilter"].as_str().map(str::to_string),
        base: args["base"].as_str().map(str::to_string),
        target: args["target"].as_str().map(str::to_string),
        include_uncommitted: args["includeUncommitted"].as_bool(),
        commits: str_vec("commits"),
        range: args["range"].as_str().map(str::to_string),
        excluded_files: str_vec("excludedFiles"),
        agent: review_target,
        model: args["model"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        effort: args["effort"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        account_id: args["accountId"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        permission_mode,
        focus: args["focus"].as_str().map(str::to_string),
        ai_dispatched: true,
        inherit_parent_client_mcp: caller.is_external().then_some(false),
    };
    let h_clone = hub.clone();
    let started = match tokio::task::spawn_blocking(move || review_service::start_review(&h_clone, input)).await {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => return tool_error(&e.to_string()),
        Err(e) => return tool_error(&format!("Failed to start review: {e}")),
    };
    let (info, meta) = started;
    if caller.is_external() {
        let _ = hub.store.record_principal_resource(
            caller.principal_id(),
            "session",
            &info.id,
            crate::util::now_ms(),
        );
    }
    let wait = args["wait"].as_bool().unwrap_or(false);
    let timeout_secs = args["timeoutSecs"].as_u64().unwrap_or(180).clamp(5, 300);
    if wait {
        let settled = review_service::wait_until_settled_cancellable(hub, &info.id, 0, timeout_secs, cancel).await;
        if settled {
            return call_review_findings(hub, caller, &json!({"reviewSessionId": info.id}));
        }
        let cancelled = cancel.is_cancelled();
        let msg = if cancelled {
            format!(
                "Wait cancelled; AI review {} (tool={}) continues running in background.",
                info.id,
                info.tool.as_str()
            )
        } else {
            format!(
                "AI review {} (tool={}) is still running after {timeout_secs}s. Call `yi_call({{\"action\":\"review.findings\",\"args\":{{\"reviewSessionId\":\"{}\"}}}})` later to check findings.",
                info.id,
                info.tool.as_str(),
                info.id
            )
        };
        return tool_ok(
            &msg,
            json!({
                "reviewSessionId": info.id,
                "agent": info.session_kind_str(),
                "tool": info.tool.as_str(),
                "status": "running",
                "settled": false,
                "cancelled": cancelled,
                "review": meta,
            }),
        );
    }

    tool_ok(
        &format!(
            "Started AI code review {} (tool={}, scope={}). Call `yi_call({{\"action\":\"review.findings\",\"args\":{{\"reviewSessionId\":\"{}\"}}}})` to inspect structured findings once complete.",
            info.id,
            info.tool.as_str(),
            meta.scope_label.as_deref().unwrap_or(&meta.scope),
            info.id
        ),
        json!({
            "reviewSessionId": info.id,
            "agent": info.session_kind_str(),
            "tool": info.tool.as_str(),
            "status": info.status,
            "settled": false,
            "review": meta,
        }),
    )
}

async fn call_review_follow_up(
    hub: &Arc<Hub>,
    caller: &CallerContext,
    cancel: &CancelToken,
    act: &ActionDef,
    args: &Value,
) -> Value {
    let review_sid = match find_child_review_id(hub, caller, args, true) {
        Ok(id) => id,
        Err(e) => return tool_error(&e.to_string()),
    };
    let Some(question) = args["question"]
        .as_str()
        .or_else(|| args["text"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return fq_schema_error("review", act, "Missing required `question`.");
    };
    let finding_id = args["findingId"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let prompt = if let Some(fid) = finding_id {
        let finding = review_service::get_review_snapshot(hub, &review_sid)
            .ok()
            .and_then(|s| s.findings.into_iter().find(|f| f.id == fid));
        review_service::format_finding_follow_up(
            fid,
            finding.as_ref().and_then(|f| f.file.as_deref()),
            finding.as_ref().and_then(|f| f.line),
            finding.as_ref().map(|f| f.title.as_str()),
            question,
        )
    } else {
        question.to_string()
    };
    let prev_seq = hub.info(&review_sid).map(|i| i.last_seq).unwrap_or(0);
    if let Err(e) = hub.send(&review_sid, &prompt, vec![], true, None) {
        return tool_error(&e.to_string());
    }
    let wait = args["wait"].as_bool().unwrap_or(false);
    let timeout_secs = args["timeoutSecs"].as_u64().unwrap_or(180).clamp(5, 300);
    if wait {
        let settled =
            review_service::wait_until_settled_cancellable(hub, &review_sid, prev_seq, timeout_secs, cancel).await;
        let reply = latest_assistant_reply_after(hub, &review_sid, prev_seq);
        let status = hub.info(&review_sid).map(|i| i.status).unwrap_or(SessionStatus::Running);
        let cancelled = !settled && cancel.is_cancelled();
        let text = if settled {
            format!(
                "Reviewer ({review_sid}) replied:\n\n{}",
                reply.as_deref().unwrap_or("(no assistant reply)")
            )
        } else if cancelled {
            format!("Wait cancelled; reviewer ({review_sid}) continues replying in background.")
        } else {
            format!("Reviewer ({review_sid}) is still replying after {timeout_secs}s.")
        };
        return tool_ok(
            &text,
            json!({
                "reviewSessionId": review_sid,
                "findingId": finding_id,
                "status": status,
                "settled": settled,
                "cancelled": cancelled,
                "reply": reply,
            }),
        );
    }
    tool_ok(
        &format!("Sent follow-up to review {review_sid}."),
        json!({"reviewSessionId": review_sid, "findingId": finding_id, "sent": true}),
    )
}

fn call_review_resolve(
    hub: &Hub,
    caller: &CallerContext,
    act: &ActionDef,
    args: &Value,
) -> Value {
    let review_sid = match find_child_review_id(hub, caller, args, true) {
        Ok(id) => id,
        Err(e) => return tool_error(&e.to_string()),
    };
    let Some(finding_id) = args["findingId"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error("review", act, "Missing required `findingId`.");
    };
    let Some(status) = args["status"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error("review", act, "Missing required `status` (`open` | `adopted` | `dismissed`).");
    };
    let note = args["note"].as_str().unwrap_or("");
    match review_service::resolve_finding(hub, &review_sid, finding_id, status, note, None, "ai") {
        Ok(res) => tool_ok(
            &format!("Marked review finding `{finding_id}` in {review_sid} as `{status}`."),
            res,
        ),
        Err(e) => tool_error(&e.to_string()),
    }
}

async fn call_review_rerun(
    hub: &Arc<Hub>,
    caller: &CallerContext,
    cancel: &CancelToken,
    _act: &ActionDef,
    args: &Value,
) -> Value {
    let review_sid = match find_child_review_id(hub, caller, args, true) {
        Ok(id) => id,
        Err(e) => return tool_error(&e.to_string()),
    };
    let note = args["note"]
        .as_str()
        .or_else(|| args["focus"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut prompt = String::from(
        "Fixes have been applied. Please re-review the current scope (inspect fresh diffs via `yi_call({\"action\":\"review.diff\"})` or read-only `git diff`), verify whether earlier findings are resolved, and report only remaining or newly introduced issues via `review.submit_findings` and a fresh `yi-review-json` block (`[]` if clean).",
    );
    if let Some(n) = note {
        prompt.push_str(&format!("\n\nAuthor notes on changes made:\n{n}"));
    }
    let prev_seq = hub.info(&review_sid).map(|i| i.last_seq).unwrap_or(0);
    if let Err(e) = hub.send(&review_sid, &prompt, vec![], true, None) {
        return tool_error(&e.to_string());
    }
    let wait = args["wait"].as_bool().unwrap_or(false);
    let timeout_secs = args["timeoutSecs"].as_u64().unwrap_or(180).clamp(5, 300);
    if wait {
        let settled =
            review_service::wait_until_settled_cancellable(hub, &review_sid, prev_seq, timeout_secs, cancel).await;
        if settled {
            return call_review_findings(hub, caller, &json!({"reviewSessionId": review_sid}));
        }
        let cancelled = cancel.is_cancelled();
        let msg = if cancelled {
            format!("Wait cancelled; re-review {review_sid} continues running in background.")
        } else {
            format!("Re-review {review_sid} is still running after {timeout_secs}s.")
        };
        return tool_ok(
            &msg,
            json!({"reviewSessionId": review_sid, "settled": false, "cancelled": cancelled}),
        );
    }
    tool_ok(
        &format!("Triggered a re-review round in {review_sid}."),
        json!({"reviewSessionId": review_sid, "sent": true}),
    )
}


pub static ACTIONS: &[ActionDef] = &[
    // Reviewer side-chat actions
    ActionDef {
        name: "scope",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::REVIEW,
        external: ExternalPolicy::InternalOnly,
        summary: "List files and metadata in the active code review scope (respecting user exclusions). Strictly read-only.",
        notes: "Available inside code review side chats. Supports `path`/`glob` filters and `offset`/`limit` paging.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "glob": {"type": "string"},
                "offset": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500}
            }
        }),
        example: || json!({"offset": 0, "limit": 200}),
    },
    ActionDef {
        name: "diff",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::REVIEW,
        external: ExternalPolicy::InternalOnly,
        summary: "Read unified git diffs for the active code review scope, a single path, or a batch of paths. Strictly read-only.",
        notes: "Available inside code review side chats. Supports `path`, `paths` (max 100), `fileOffset`/`fileLimit`, and `offset`/`maxChars`.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "paths": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                "fileOffset": {"type": "integer", "minimum": 0},
                "fileLimit": {"type": "integer", "minimum": 1, "maximum": 100},
                "offset": {"type": "integer", "minimum": 0},
                "maxChars": {"type": "integer", "minimum": 400, "maximum": 48000}
            }
        }),
        example: || json!({"fileOffset": 0, "fileLimit": 20}),
    },
    ActionDef {
        name: "submit_findings",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::REVIEW,
        external: ExternalPolicy::InternalOnly,
        summary: "Record structured code review findings directly in Yi Console for this review side chat.",
        notes: "Available inside code review side chats (does not modify files or git). Pass `findings: []` if clean, plus an optional `prose` summary.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "prose": {"type": "string", "description": "Brief overall review summary"},
                "findings": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "severity": {"type": "string", "enum": ["high", "medium", "low"]},
                            "title": {"type": "string"},
                            "file": {"type": "string"},
                            "line": {"type": "integer", "minimum": 1},
                            "summary": {"type": "string"},
                            "suggestion": {"type": "string"}
                        },
                        "required": ["severity", "title", "summary"]
                    }
                }
            },
            "required": ["findings"]
        }),
        example: || json!({"prose": "Found 1 bug.", "findings": [{"severity": "high", "title": "Nil check missing", "file": "src/main.rs", "line": 42, "summary": "Unwraps None on empty input", "suggestion": "Return Result error"}]}),
    },
    // Main-session orchestration actions
    ActionDef {
        name: "list",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List AI code review side chats associated with the current (or target) session and their finding counts.",
        notes: "External MCP callers may pass optional `parentSessionId` to filter to one parent session.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "parentSessionId": {"type": "string", "description": "Optional parent session ID filter (for external MCP callers)"}
            }
        }),
        example: || json!({}),
    },
    ActionDef {
        name: "findings",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Read structured findings, dispositions (`open`/`adopted`/`dismissed`), and follow-up threads for a code review.",
        notes: "Omit `reviewSessionId` to inspect the latest review of the current (or `parentSessionId`) session.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "reviewSessionId": {"type": "string", "description": "Review side chat id (defaults to latest)"},
                "parentSessionId": {"type": "string", "description": "Optional parent session ID (for external MCP callers)"}
            }
        }),
        example: || json!({}),
    },
    ActionDef {
        name: "start",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Launch a cross-tool AI code review side chat for uncommitted, branch, commit, or range changes.",
        notes: "Main sessions or authorized external callers with an AI `parentSessionId` (max 2 concurrent active reviews). Scope parameters: `uncommitted` (default) uses `uncommittedFilter`; `branch` uses `base`/`target`/`includeUncommitted`; `commits` requires `commits[]`; `range` requires `range`. Automatically picks a different installed AI tool when `agent`/`tool` is omitted; explicit `permissionMode` cannot exceed the caller/parent ceiling. Set `wait: true` to block until completion (up to `timeoutSecs`, default 180s) and return structured findings directly.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "parentSessionId": {"type": "string", "description": "Required for unbound external MCP callers: target AI parent session ID"},
                "scope": {"type": "string", "enum": ["uncommitted", "branch", "commits", "range"], "description": "Review scope (default: `uncommitted`)"},
                "uncommittedFilter": {"type": "string", "enum": ["all", "tracked", "staged"], "description": "For `scope: \"uncommitted\"`: which uncommitted changes to review (default: `all`)"},
                "base": {"type": "string", "description": "For `scope: \"branch\"`: base branch/ref"},
                "target": {"type": "string", "description": "For `scope: \"branch\"`: target branch/ref (defaults to HEAD)"},
                "includeUncommitted": {"type": "boolean", "description": "For `scope: \"branch\"`: also include working-tree uncommitted changes (default false)"},
                "commits": {"type": "array", "items": {"type": "string"}, "description": "Required for `scope: \"commits\"`: list of commit hashes to review"},
                "range": {"type": "string", "description": "Required for `scope: \"range\"`: Git range expression like `A..B` or `A...B`"},
                "excludedFiles": {"type": "array", "items": {"type": "string"}, "description": "Optional repo-relative paths to exclude from review scope"},
                "agent": {"type": "string", "description": "Optional reviewer AI agent ID (e.g. \"claude\", \"codex\", \"acp:<id>\"); omits to auto-pick a different installed agent"},
                "tool": {"type": "string", "description": "Optional reviewer AI tool (legacy alias of `agent`)"},
                "acpAgentId": {"type": "string", "description": "Custom ACP agent ID when `tool` is `acp`"},
                "model": {"type": "string", "description": "Optional reviewer model override"},
                "effort": {"type": "string", "description": "Optional reviewer reasoning effort override"},
                "accountId": {"type": "string", "description": "Optional reviewer account ID"},
                "permissionMode": {"type": "string", "enum": ["plan", "default", "acceptEdits", "auto", "bypass"], "description": "Optional permission mode (cannot exceed caller/parent ceiling)"},
                "focus": {"type": "string", "description": "Extra review instructions or areas to focus on"},
                "wait": {"type": "boolean", "description": "Wait until review finishes and return findings (default false)"},
                "timeoutSecs": {"type": "integer", "minimum": 5, "maximum": 300, "description": "Max wait seconds when `wait: true` (default 180)"}
            }
        }),
        example: || json!({"scope": "uncommitted", "focus": "Check concurrency and error handling", "wait": true}),
    },
    ActionDef {
        name: "follow_up",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Ask a follow-up question or discuss a specific finding with the AI reviewer (synced with Diff inline threads).",
        notes: "Use to clarify or challenge a finding with the reviewer (after applying code fixes, use `review.rerun` instead for a fresh diff review). Pass `findingId` (e.g. \"ri-0\") to attach `<yi-review-ref>` to that finding's thread. Set `wait: true` to wait for the reply.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "reviewSessionId": {"type": "string", "description": "Defaults to latest review"},
                "parentSessionId": {"type": "string", "description": "Optional parent session ID (for external MCP callers)"},
                "findingId": {"type": "string", "description": "Optional finding id (e.g. ri-0)"},
                "question": {"type": "string", "description": "Question or discussion message for the reviewer"},
                "wait": {"type": "boolean", "description": "Wait for the reviewer's reply before returning (default false)"},
                "timeoutSecs": {"type": "integer", "minimum": 5, "maximum": 300, "description": "Max wait seconds when `wait: true` (default 180)"}
            },
            "required": ["question"]
        }),
        example: || json!({"findingId": "ri-0", "question": "Does this still apply given the caller already holds delivery_lock?", "wait": true}),
    },
    ActionDef {
        name: "resolve",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Update a review finding's disposition (`open`, `adopted`, or `dismissed`) with an optional note.",
        notes: "Persisted in SQLite and synced live to Diff inline cards and ReviewSidePane.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "reviewSessionId": {"type": "string", "description": "Defaults to latest review"},
                "parentSessionId": {"type": "string", "description": "Optional parent session ID (for external MCP callers)"},
                "findingId": {"type": "string"},
                "status": {"type": "string", "enum": ["open", "adopted", "dismissed"]},
                "note": {"type": "string", "description": "Optional explanation of fix or dismissal reason"}
            },
            "required": ["findingId", "status"]
        }),
        example: || json!({"findingId": "ri-0", "status": "adopted", "note": "Fixed by adding None check and unit test."}),
    },
    ActionDef {
        name: "rerun",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Ask an existing review side chat to re-review changes after fixes have been applied.",
        notes: "Prompts the reviewer to inspect fresh diffs and submit a new round of structured findings. Set `wait: true` to wait for the new round's findings.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "reviewSessionId": {"type": "string", "description": "Defaults to latest review"},
                "parentSessionId": {"type": "string", "description": "Optional parent session ID (for external MCP callers)"},
                "note": {"type": "string", "description": "Summary of fixes applied since the last round"},
                "wait": {"type": "boolean", "description": "Wait until the re-review finishes and return findings (default false)"},
                "timeoutSecs": {"type": "integer", "minimum": 5, "maximum": 300, "description": "Max wait seconds when `wait: true` (default 180)"}
            }
        }),
        example: || json!({"note": "Fixed ri-0 and ri-1; please verify.", "wait": true}),
    },
];


