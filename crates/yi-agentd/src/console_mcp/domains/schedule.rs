//! `schedule` domain for `yi_console` (daemon-hosted persistent session scheduled tasks).
//!
//! Converges recurring cron schedules and one-shot delayed triggers onto `yi-agentd` so tasks
//! survive idle AI tool process releases, LRU evictions, sleep/wake cycles, and daemon restarts.

use super::{blocking_val, CallCtx};
use crate::capabilities::CallerContext;
use crate::hub::Hub;
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{
    fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy,
};
use crate::scheduler::{
    parse_overlap_policy, CreateScheduleInput, UpdateScheduleInput, MAX_SCHEDULES_PER_SESSION,
    MIN_ONCE_DELAY_SECS,
};
use serde_json::{json, Value};
use std::sync::Arc;
use yi_proto::{ErrorDetail, EventBody, ExternalMcpTier};

pub const NAME: &str = "schedule";
pub const SUMMARY: &str = "Manage persistent daemon-hosted scheduled tasks (cron and one-shot timers) for this session (create, list, get, update, delete).";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

fn emit_audit(
    hub: &Hub,
    caller: &CallerContext,
    action: &str,
    summary: String,
    args: Value,
    result_summary: String,
    result_detail: ErrorDetail,
) {
    if let Some(sid) = caller.session_id_for_events().filter(|s| !s.is_empty()) {
        hub.desktop_event(
            sid,
            EventBody::ConsoleAction {
                confirm_id: format!("sched-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                status: "executed".into(),
                domain: NAME.into(),
                action: action.into(),
                summary,
                args,
                result_summary: Some(result_summary),
                result_detail: Some(result_detail),
            },
        );
    }
}

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller = ctx.caller;
    let Some(sess) = caller.bound_session(hub) else {
        return tool_error(&format!("schedule.{} requires a bound session", act.name));
    };
    let is_write = act.access != ActionAccess::ReadOnly;
    if let Err(msg) = caller.check_session_access(hub, &sess, is_write) {
        return tool_error(&msg);
    }

    let sid = sess.id.clone();
    let created_by = if caller.is_external() {
        "external".to_string()
    } else {
        "ai".to_string()
    };
    let active_sched_id = hub.active_schedule_id(&sid);
    let audit_sid = caller
        .session_id_for_events()
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    match act.name {
        "list" => {
            let h = hub.clone();
            let active = active_sched_id.clone();
            blocking_val(move || call_list(&h, &sid, active)).await
        }
        "get" => {
            let h = hub.clone();
            let a = args;
            blocking_val(move || call_get(&h, &sid, act, &a)).await
        }
        "create" => {
            if let Some(ref active_id) = active_sched_id {
                return tool_error(&format!(
                    "Creating new schedules is forbidden during an unattended scheduled turn (active schedule `{active_id}`). Report your recommendation to the user in your reply instead."
                ));
            }
            let h = hub.clone();
            let a = args.clone();
            let res = blocking_val(move || call_create(&h, &sid, &created_by, act, &a)).await;
            if !res["isError"].as_bool().unwrap_or(false) {
                if let Some(sched) = res["structuredContent"].get("schedule") {
                    let name = sched["name"].as_str().unwrap_or("");
                    let trigger = sched["cronExpr"]
                        .as_str()
                        .map(|e| format!("cron `{e}`"))
                        .or_else(|| sched["nextRunAtIso"].as_str().map(|t| format!("once at {t}")))
                        .unwrap_or_else(|| "scheduled".into());
                    let summary = format!("Create scheduled task \"{name}\" ({trigger})");
                    let result_summary = format!("Created scheduled task \"{name}\" ({trigger})");
                    let detail = ErrorDetail::new("console.resultScheduleCreated")
                        .param("name", name)
                        .param("trigger", trigger);
                    if audit_sid.is_some() {
                        emit_audit(hub, caller, "create", summary, args, result_summary, detail);
                    }
                }
            }
            res
        }
        "update" => {
            let Some(target_id) = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return fq_schema_error(NAME, act, "Missing required schedule `id`.");
            };
            if let Some(ref active_id) = active_sched_id {
                let mutates_other_fields = [
                    "name",
                    "prompt",
                    "cron",
                    "delaySeconds",
                    "runAt",
                    "overlapPolicy",
                    "maxRuns",
                    "expiresAt",
                ]
                .iter()
                .any(|k| args.get(*k).is_some());
                let only_self_pause = target_id == active_id
                    && args.get("enabled").and_then(Value::as_bool) == Some(false)
                    && !mutates_other_fields;
                if !only_self_pause {
                    return tool_error(&format!(
                        "During an unattended scheduled turn, you may only pause (`enabled: false`) or delete the currently executing schedule (`{active_id}`); modifying schedule fields or targeting other schedules is forbidden."
                    ));
                }
            }
            let h = hub.clone();
            let a = args.clone();
            let res = blocking_val(move || call_update(&h, &sid, act, &a)).await;
            if !res["isError"].as_bool().unwrap_or(false) {
                if let Some(sched) = res["structuredContent"].get("schedule") {
                    let name = sched["name"].as_str().unwrap_or("");
                    let enabled = sched["enabled"].as_bool().unwrap_or(false);
                    let summary = if !enabled && args.get("enabled").and_then(Value::as_bool) == Some(false) {
                        format!("Pause scheduled task \"{name}\"")
                    } else {
                        format!("Update scheduled task \"{name}\"")
                    };
                    let detail = ErrorDetail::new("console.resultScheduleUpdated").param("name", name);
                    if audit_sid.is_some() {
                        emit_audit(hub, caller, "update", summary.clone(), args, summary, detail);
                    }
                }
            }
            res
        }
        "delete" => {
            let Some(target_id) = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return fq_schema_error(NAME, act, "Missing required schedule `id`.");
            };
            if let Some(ref active_id) = active_sched_id {
                if target_id != active_id {
                    return tool_error(&format!(
                        "During an unattended scheduled turn, you may only delete the currently executing schedule (`{active_id}`), not `{target_id}`."
                    ));
                }
            }
            let h = hub.clone();
            let a = args.clone();
            let res = blocking_val(move || call_delete(&h, &sid, act, &a)).await;
            if !res["isError"].as_bool().unwrap_or(false) {
                let name = res["structuredContent"]["deleted"]["name"]
                    .as_str()
                    .unwrap_or(target_id);
                let summary = format!("Delete scheduled task \"{name}\"");
                let detail = ErrorDetail::new("console.resultScheduleDeleted").param("name", name);
                if audit_sid.is_some() {
                    emit_audit(hub, caller, "delete", summary.clone(), args, summary, detail);
                }
            }
            res
        }
        _ => tool_error(&format!("Unknown action: {NAME}.{}", act.name)),
    }
}

fn call_list(hub: &Arc<Hub>, sid: &str, active_schedule_id: Option<String>) -> Value {
    let now = hub.schedules.now();
    let tz = yi_bots::builtin::cron::local_timezone_label(now);
    match hub.schedules.list(hub, Some(sid)) {
        Ok(list) => {
            let text = if list.is_empty() {
                format!("No scheduled tasks configured for this session (host timezone: {tz}).")
            } else {
                let mut lines = vec![format!(
                    "{} scheduled task(s) for this session (host timezone: {tz}):",
                    list.len()
                )];
                for s in &list {
                    let state = if s.enabled {
                        "enabled"
                    } else {
                        s.paused_reason.as_deref().unwrap_or("paused")
                    };
                    let trigger = s
                        .cron_expr
                        .as_deref()
                        .map(|c| format!("cron `{c}`"))
                        .unwrap_or_else(|| "once".into());
                    let next = s
                        .next_run_at_iso
                        .as_deref()
                        .unwrap_or("-");
                    lines.push(format!(
                        "- `{}` \"{}\" [{}] ({}, next: {}, runs: {})",
                        s.id, s.name, state, trigger, next, s.run_count
                    ));
                }
                lines.join("\n")
            };
            tool_ok(
                &text,
                json!({
                    "sessionId": sid,
                    "hostTimezone": tz,
                    "activeScheduleId": active_schedule_id,
                    "schedules": list,
                }),
            )
        }
        Err(e) => tool_error(&e.to_string()),
    }
}

fn call_get(hub: &Arc<Hub>, sid: &str, act: &'static ActionDef, args: &Value) -> Value {
    let Some(id) = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error(NAME, act, "Missing required schedule `id`.");
    };
    let sched = match hub.schedules.get(hub, id) {
        Ok(s) => s,
        Err(e) => return tool_error(&e.to_string()),
    };
    if sched.session_id != sid {
        return tool_error(&format!("Scheduled task `{id}` does not belong to this session"));
    }
    let limit = args["runsLimit"].as_u64().unwrap_or(10).clamp(1, 50) as usize;
    let runs = hub.schedules.runs(hub, id, limit).unwrap_or_default();
    let text = format!(
        "Scheduled task `{}` (\"{}\"): kind={}, enabled={}, runs={}, next={}",
        sched.id,
        sched.name,
        sched.kind.as_str(),
        sched.enabled,
        sched.run_count,
        sched.next_run_at_iso.as_deref().unwrap_or("-"),
    );
    tool_ok(
        &text,
        json!({
            "schedule": sched,
            "runs": runs,
        }),
    )
}

fn call_create(
    hub: &Arc<Hub>,
    sid: &str,
    created_by: &str,
    act: &'static ActionDef,
    args: &Value,
) -> Value {
    let Some(prompt) = args["prompt"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error(NAME, act, "Missing required `prompt` text for the scheduled task.");
    };
    let overlap = match parse_overlap_policy(args["overlapPolicy"].as_str()) {
        Ok(v) => v,
        Err(e) => return tool_error(&e.to_string()),
    };
    let max_runs = match args.get("maxRuns") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(n) => Some(n),
            None => return fq_schema_error(NAME, act, "`maxRuns` must be a positive integer."),
        },
    };
    let input = CreateScheduleInput {
        session_id: sid.to_string(),
        name: args["name"].as_str().map(str::to_string),
        prompt: prompt.to_string(),
        cron: args["cron"].as_str().map(str::to_string),
        delay_seconds: args["delaySeconds"].as_i64(),
        run_at: args.get("runAt").filter(|v| !v.is_null()).cloned(),
        overlap_policy: overlap,
        max_runs,
        expires_at: args.get("expiresAt").filter(|v| !v.is_null()).cloned(),
        enabled: args["enabled"].as_bool(),
        created_by: created_by.to_string(),
    };
    match hub.schedules.create(hub, input) {
        Ok(out) => {
            let s = &out.schedule;
            let mut text = format!(
                "Created scheduled task `{}` (\"{}\"): kind={}, next={} (host timezone: {}).",
                s.id,
                s.name,
                s.kind.as_str(),
                s.next_run_at_iso.as_deref().unwrap_or("-"),
                out.host_timezone,
            );
            for w in &out.warnings {
                text.push_str(&format!("\nWarning: {w}"));
            }
            tool_ok(
                &text,
                json!({
                    "schedule": out.schedule,
                    "hostTimezone": out.host_timezone,
                    "warnings": out.warnings,
                }),
            )
        }
        Err(e) => tool_error(&e.to_string()),
    }
}

fn call_update(hub: &Arc<Hub>, sid: &str, act: &'static ActionDef, args: &Value) -> Value {
    let Some(id) = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error(NAME, act, "Missing required schedule `id`.");
    };
    let existing = match hub.schedules.get(hub, id) {
        Ok(s) => s,
        Err(e) => return tool_error(&e.to_string()),
    };
    if existing.session_id != sid {
        return tool_error(&format!("Scheduled task `{id}` does not belong to this session"));
    }
    let overlap = match parse_overlap_policy(args["overlapPolicy"].as_str()) {
        Ok(v) => v,
        Err(e) => return tool_error(&e.to_string()),
    };
    let max_runs = match args.get("maxRuns") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(n) => Some(Some(n)),
            None => return fq_schema_error(NAME, act, "`maxRuns` must be a positive integer or null."),
        },
    };
    let expires_at = match args.get("expiresAt") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => Some(Some(v.clone())),
    };
    let input = UpdateScheduleInput {
        id: id.to_string(),
        name: args["name"].as_str().map(str::to_string),
        prompt: args["prompt"].as_str().map(str::to_string),
        cron: args["cron"].as_str().map(str::to_string),
        delay_seconds: args["delaySeconds"].as_i64(),
        run_at: args.get("runAt").filter(|v| !v.is_null()).cloned(),
        overlap_policy: overlap,
        enabled: args["enabled"].as_bool(),
        max_runs,
        expires_at,
    };
    match hub.schedules.update(hub, input) {
        Ok(s) => {
            let text = format!(
                "Updated scheduled task `{}` (\"{}\"): enabled={}, next={}.",
                s.id,
                s.name,
                s.enabled,
                s.next_run_at_iso.as_deref().unwrap_or("-"),
            );
            tool_ok(&text, json!({ "schedule": s }))
        }
        Err(e) => tool_error(&e.to_string()),
    }
}

fn call_delete(hub: &Arc<Hub>, sid: &str, act: &'static ActionDef, args: &Value) -> Value {
    let Some(id) = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error(NAME, act, "Missing required schedule `id`.");
    };
    let existing = match hub.schedules.get(hub, id) {
        Ok(s) => s,
        Err(e) => return tool_error(&e.to_string()),
    };
    if existing.session_id != sid {
        return tool_error(&format!("Scheduled task `{id}` does not belong to this session"));
    }
    match hub.schedules.delete(hub, id) {
        Ok(deleted) => tool_ok(
            &format!("Deleted scheduled task `{}` (\"{}\").", deleted.id, deleted.name),
            json!({ "deleted": deleted }),
        ),
        Err(e) => tool_error(&e.to_string()),
    }
}

pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "create",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::RequireAnchor(ExternalMcpTier::Collaborator),
        summary: "Create a persistent daemon-hosted scheduled task (cron or one-shot) that wakes and messages this session on schedule.",
        notes: "PREFERRED over built-in CLI timers/cron because Yi Console's daemon triggers schedules reliably even after idle tool process releases or restarts (max 20 schedules per session). Provide `prompt` plus exactly ONE trigger: `cron` (5-field local host time: `min hour dom month dow`), `delaySeconds` (>= 10), or `runAt` (ISO-8601 or Unix ms). Defaults: `overlapPolicy` is `skip` for cron and `queue` for one-shot. Forbidden inside an unattended scheduled turn or in read-only `plan` mode. Supports `idempotencyKey`.",
        input_schema: || json!({
            "type": "object",
            "required": ["prompt"],
            "properties": {
                "name": {"type": "string", "description": "Optional short label (auto-derived from prompt if omitted, max 80 chars)"},
                "prompt": {"type": "string", "description": "Instruction delivered to this session whenever the schedule triggers"},
                "cron": {"type": "string", "description": "Standard 5-field cron expression in host local time (minute hour day month weekday, e.g. `0 9 * * 1-5` or `*/30 * * * *`)"},
                "delaySeconds": {"type": "integer", "minimum": MIN_ONCE_DELAY_SECS, "description": "One-shot delay in seconds from now (mutually exclusive with `cron` and `runAt`)"},
                "runAt": {"oneOf": [{"type": "string"}, {"type": "integer"}], "description": "One-shot target time as ISO-8601 string or Unix ms timestamp (mutually exclusive with `cron` and `delaySeconds`)"},
                "overlapPolicy": {"type": "string", "enum": ["skip", "queue"], "description": "Behavior if session is busy when triggered (`skip` default for cron; `queue` default for one-shot)"},
                "maxRuns": {"type": "integer", "minimum": 1, "description": "Optional maximum number of runs before auto-disabling (cron only; one-shot is always 1)"},
                "expiresAt": {"oneOf": [{"type": "string"}, {"type": "integer"}], "description": "Optional deadline (ISO-8601 or Unix ms) after which the schedule stops firing"},
                "enabled": {"type": "boolean", "description": "Whether the schedule starts enabled (default true)"},
                "idempotencyKey": {"type": "string", "description": "Optional client idempotency key (1..=128 chars) preventing duplicate creation on retries"}
            }
        }),
        example: || json!({
            "name": "Weekday CI check",
            "cron": "0 9 * * 1-5",
            "prompt": "Check the latest CI failures on main and summarize any new regressions.",
            "overlapPolicy": "skip"
        }),
    },
    ActionDef {
        name: "list",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::RequireAnchor(ExternalMcpTier::Readonly),
        summary: "List all scheduled tasks for this session with next trigger time, host timezone, and last run status.",
        notes: "Only returns schedules belonging to the current session.",
        input_schema: || json!({"type": "object", "properties": {}}),
        example: || json!({}),
    },
    ActionDef {
        name: "get",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::RequireAnchor(ExternalMcpTier::Readonly),
        summary: "Inspect a single scheduled task and its recent run history.",
        notes: "Only inspects schedules belonging to the current session.",
        input_schema: || json!({
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {"type": "string", "description": "Schedule ID (e.g. `sch_...`)"},
                "runsLimit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Number of recent runs to include (default 10)"}
            }
        }),
        example: || json!({"id": "sch_0123456789", "runsLimit": 10}),
    },
    ActionDef {
        name: "update",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::RequireAnchor(ExternalMcpTier::Collaborator),
        summary: "Update, pause (`enabled: false`), or resume (`enabled: true`) a scheduled task belonging to this session.",
        notes: "During an unattended scheduled turn, ONLY pausing the currently executing schedule (`{\"id\":\"<activeId>\",\"enabled\":false}` with no other fields) is permitted; all other edits are forbidden.",
        input_schema: || json!({
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {"type": "string", "description": "Schedule ID to update"},
                "name": {"type": "string"},
                "prompt": {"type": "string"},
                "cron": {"type": "string", "description": "Switch to or update 5-field cron expression"},
                "delaySeconds": {"type": "integer", "minimum": MIN_ONCE_DELAY_SECS},
                "runAt": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
                "overlapPolicy": {"type": "string", "enum": ["skip", "queue"]},
                "enabled": {"type": "boolean", "description": "Set false to pause, true to resume"},
                "maxRuns": {"oneOf": [{"type": "integer", "minimum": 1}, {"type": "null"}]},
                "expiresAt": {"oneOf": [{"type": "string"}, {"type": "integer"}, {"type": "null"}]}
            }
        }),
        example: || json!({"id": "sch_0123456789", "enabled": false}),
    },
    ActionDef {
        name: "delete",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::RequireAnchor(ExternalMcpTier::Collaborator),
        summary: "Delete a scheduled task (and remove any queued trigger from it) belonging to this session.",
        notes: "During an unattended scheduled turn, you may only delete the currently executing schedule ID (e.g. once its stop condition is satisfied).",
        input_schema: || json!({
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {"type": "string", "description": "Schedule ID to delete"}
            }
        }),
        example: || json!({"id": "sch_0123456789"}),
    },
];

// Keep constant referenced cleanly for static checks
const _MAX_PER_SESSION_REF: usize = MAX_SCHEDULES_PER_SESSION;
