//! Daemon-hosted scheduled task engine (`SessionScheduler`) for ordinary structured AI sessions.
//!
//! Keeps schedules alive across idle AI process releases (`Hub::release_idle`), LRU evictions
//! (`Hub::make_room`), system sleep/wake wall-clock jumps, and daemon restarts without forcing
//! idle CLI child processes to remain resident in memory.

use crate::hub::Hub;
use crate::util::now_ms;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};
use yi_bots::builtin::cron::{self, Cron};
use yi_proto::{
    error_codes, methods, AppError, ErrorDetail, EventBody, ScheduleOverlapPolicy,
    SchedulePreviewResult, SessionInfo, SessionMode, SessionSchedule, SessionScheduleKind,
    SessionScheduleRun, ToolKind,
};

pub const SCHEDULE_ORIGIN: &str = "schedule";
pub const MAX_SCHEDULES_PER_SESSION: usize = 20;
pub const MAX_SCHEDULES_HOST: usize = 200;
pub const MAX_SCHEDULE_PROMPT_BYTES: usize = 8 * 1024;
pub const MAX_SCHEDULE_NAME_CHARS: usize = 80;
pub const MIN_ONCE_DELAY_SECS: i64 = 10;
pub const HIGH_FREQ_CRON_WARN_SECS: i64 = 5 * 60;
pub const CRON_MISFIRE_GRACE_MS: i64 = 120_000;
pub const ONCE_MISFIRE_GRACE_MS: i64 = 15 * 60 * 1000;
pub const MAX_CONSECUTIVE_ERRORS: u32 = 5;
pub const KEEP_RUNS_PER_SCHEDULE: usize = 50;
pub const MAX_CONCURRENT_SCHEDULE_WAKES: usize = 3;
const TICK_MAX_SLEEP_MS: u64 = 15_000;

/// Outcome of delivering a scheduled trigger into its owning session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduledDeliverOutcome {
    Sent,
    Queued,
    Skipped(String),
    Failed(String),
}

/// Parsed `<yi-schedule ...>body</yi-schedule>` envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedScheduleEnvelope {
    pub id: String,
    pub name: String,
    pub trigger: String,
    pub expr: Option<String>,
    pub run: Option<u32>,
    pub scheduled_at: Option<String>,
    pub body: String,
}

fn escape_xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape_xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        if let Some(after) = tail.strip_prefix("&quot;") {
            out.push('"');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("&lt;") {
            out.push('<');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("&gt;") {
            out.push('>');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("&amp;") {
            out.push('&');
            rest = after;
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Build the clean persisted `<yi-schedule ...>` prompt wrapper sent as a `UserMessage`
/// (`origin: "schedule"`). Unattended execution instructions are injected separately into
/// `adapter_text` by `deliver.rs` so the chat timeline stays uncluttered.
pub fn format_schedule_message(
    sched: &SessionSchedule,
    run_no: u32,
    scheduled_at_ms: i64,
) -> String {
    let scheduled_iso = cron::format_local_iso(scheduled_at_ms)
        .unwrap_or_else(|| scheduled_at_ms.to_string());
    let mut header = format!(
        "<yi-schedule id=\"{}\" name=\"{}\" trigger=\"{}\"",
        escape_xml_attr(&sched.id),
        escape_xml_attr(&sched.name),
        sched.kind.as_str(),
    );
    if let Some(ref expr) = sched.cron_expr {
        header.push_str(&format!(" expr=\"{}\"", escape_xml_attr(expr)));
    }
    header.push_str(&format!(
        " run=\"{}\" scheduledAt=\"{}\">\n{}\n</yi-schedule>",
        run_no,
        escape_xml_attr(&scheduled_iso),
        sched.prompt.trim(),
    ));
    header
}

/// Parse a `<yi-schedule ...>...</yi-schedule>` message produced by [`format_schedule_message`].
pub fn parse_schedule_envelope(text: &str) -> Option<ParsedScheduleEnvelope> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("<yi-schedule")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let body_and_close = trimmed.strip_suffix("</yi-schedule>")?;
    let mut in_quote = false;
    let mut gt_idx = None;
    let attr_scan = &body_and_close["<yi-schedule".len()..];
    for (idx, b) in attr_scan.bytes().enumerate() {
        if b == b'"' {
            in_quote = !in_quote;
        } else if b == b'>' && !in_quote {
            gt_idx = Some(idx);
            break;
        }
    }
    let gt = gt_idx?;
    let attr_str = &attr_scan[..gt];
    let body = attr_scan[gt + 1..].trim().to_string();

    let mut id = String::new();
    let mut name = String::new();
    let mut trigger = String::new();
    let mut expr = None;
    let mut run = None;
    let mut scheduled_at = None;

    let mut cur = attr_str.trim_start();
    while !cur.is_empty() {
        let eq = cur.find('=')?;
        let key = cur[..eq].trim();
        let after_eq = cur[eq + 1..].trim_start();
        let after_q = after_eq.strip_prefix('"')?;
        let end_q = after_q.find('"')?;
        let val = unescape_xml_attr(&after_q[..end_q]);
        match key {
            "id" => id = val,
            "name" => name = val,
            "trigger" => trigger = val,
            "expr" => {
                if !val.is_empty() {
                    expr = Some(val);
                }
            }
            "run" => run = val.parse::<u32>().ok(),
            "scheduledAt" => {
                if !val.is_empty() {
                    scheduled_at = Some(val);
                }
            }
            _ => {}
        }
        cur = after_q[end_q + 1..].trim_start();
    }

    if id.is_empty() {
        return None;
    }
    Some(ParsedScheduleEnvelope {
        id,
        name,
        trigger,
        expr,
        run,
        scheduled_at,
        body,
    })
}

/// Strip `<yi-schedule ...>` tags into a compact human-readable one-line summary for rewind digests
/// or fallback titles.
pub fn summarize_schedule_envelope(text: &str) -> Option<String> {
    let env = parse_schedule_envelope(text)?;
    let name = env.name.trim();
    let body = env.body.trim();
    if !name.is_empty() && !body.is_empty() && name != body {
        Some(format!("[Scheduled: {name}] {body}"))
    } else if !name.is_empty() {
        Some(format!("[Scheduled: {name}]"))
    } else if !body.is_empty() {
        Some(format!("[Scheduled] {body}"))
    } else {
        None
    }
}

/// Concise unattended-turn guidance prepended to `adapter_text` ONLY (never stored in timeline).
pub fn format_schedule_adapter_context(env: &ParsedScheduleEnvelope) -> String {
    let id = escape_xml_attr(&env.id);
    let name = escape_xml_attr(&env.name);
    format!(
        "<yi-schedule-context>\n\
         This turn was automatically triggered by Yi Console's scheduled task runner (scheduleId=\"{id}\", name=\"{name}\"). \
         Treat this as an unattended scheduled execution: stay focused on the task prompt, avoid unnecessary interactive prompts or questions, and report results concisely. \
         During a scheduled turn, creating or modifying schedules is disabled; only call `schedule.delete` or `schedule.update({{\"id\":\"{id}\",\"enabled\":false}})` if this task's explicit stop condition has been met.\n\
         </yi-schedule-context>"
    )
}

/// Map `yi_bots::builtin::cron::Cron::parse` errors from `connector.cron*` to `schedule.cron*`.
pub fn parse_cron(expr: &str) -> Result<Cron> {
    let trimmed = expr.trim();
    match Cron::parse(trimmed) {
        Ok(c) => Ok(c),
        Err(e) => {
            if let Some(app) = e.downcast_ref::<AppError>() {
                let mut cloned = app.clone();
                if let Some(ref mut detail) = cloned.detail {
                    if let Some(suffix) = detail.key.strip_prefix("connector.") {
                        detail.key = format!("schedule.{suffix}");
                    }
                }
                return Err(cloned.into());
            }
            Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.cronInvalidValue",
                format!("Invalid cron expression: {trimmed}"),
            )
            .param("part", trimmed)
            .into())
        }
    }
}

fn parse_timestamp_value(v: &Value, field: &str) -> Result<i64> {
    if let Some(ms) = v.as_i64() {
        if ms <= 0 {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.invalidTimestamp",
                format!("`{field}` must be a positive Unix millisecond timestamp or ISO-8601 string"),
            )
            .param("field", field)
            .into());
        }
        return Ok(ms);
    }
    if let Some(s) = v.as_str() {
        if let Some(ms) = cron::parse_rfc3339_or_local_iso_ms(s) {
            return Ok(ms);
        }
    }
    Err(AppError::coded(
        error_codes::INVALID_PARAMS,
        "schedule.invalidTimestamp",
        format!("Invalid timestamp for `{field}` (expected Unix ms or ISO-8601 string)"),
    )
    .param("field", field)
    .into())
}

fn normalize_name(raw: Option<&str>, prompt: &str) -> String {
    let candidate = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("Scheduled task"));
    let collapsed: String = candidate
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let clipped: String = collapsed.chars().take(MAX_SCHEDULE_NAME_CHARS).collect();
    if clipped.is_empty() {
        "Scheduled task".into()
    } else {
        clipped
    }
}

fn validate_prompt(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "schedule.emptyPrompt",
            "Schedule prompt cannot be empty",
        )
        .into());
    }
    if trimmed.len() > MAX_SCHEDULE_PROMPT_BYTES {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "schedule.promptTooLarge",
            format!("Schedule prompt exceeds maximum size ({MAX_SCHEDULE_PROMPT_BYTES} bytes)"),
        )
        .param("maxBytes", MAX_SCHEDULE_PROMPT_BYTES as i64)
        .into());
    }
    Ok(trimmed.to_string())
}

/// Only ordinary top-level structured AI sessions may own session scheduled tasks.
pub fn ensure_eligible_session(info: &SessionInfo) -> Result<()> {
    let eligible = info.tool.has_process()
        && info.tool != ToolKind::Shell
        && info.mode == SessionMode::Structured
        && info.parent_id.is_none()
        && !info.side_chat
        && info.workspace_dir.is_none()
        && info.bot.is_none()
        && info.review.is_none()
        && info.collab.is_none();
    if !eligible {
        return Err(AppError::coded(
            error_codes::UNSUPPORTED,
            "schedule.sessionUnsupported",
            "Scheduled tasks are only supported on top-level structured AI chat sessions",
        )
        .into());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct CreateScheduleInput {
    pub session_id: String,
    pub name: Option<String>,
    pub prompt: String,
    pub cron: Option<String>,
    pub delay_seconds: Option<i64>,
    pub run_at: Option<Value>,
    pub overlap_policy: Option<ScheduleOverlapPolicy>,
    pub max_runs: Option<u32>,
    pub expires_at: Option<Value>,
    pub enabled: Option<bool>,
    pub created_by: String,
}

#[derive(Debug, Clone)]
pub struct CreateScheduleOutput {
    pub schedule: SessionSchedule,
    pub warnings: Vec<String>,
    pub host_timezone: String,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateScheduleInput {
    pub id: String,
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub cron: Option<String>,
    pub delay_seconds: Option<i64>,
    pub run_at: Option<Value>,
    pub overlap_policy: Option<ScheduleOverlapPolicy>,
    pub enabled: Option<bool>,
    pub max_runs: Option<Option<u32>>,
    pub expires_at: Option<Option<Value>>,
}

#[derive(Debug, Clone, Default)]
pub struct PreviewScheduleInput {
    pub cron: Option<String>,
    pub delay_seconds: Option<i64>,
    pub run_at: Option<Value>,
    pub count: Option<usize>,
}

struct InFlightGuard {
    set: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.set.lock().unwrap().remove(&self.id);
    }
}

struct ClaimedDispatch {
    schedule: SessionSchedule,
    scheduled_at: i64,
    claimed_updated_at: i64,
    claimed_next_run_at: Option<i64>,
    run_no: u32,
    manual: bool,
    effective_overlap: ScheduleOverlapPolicy,
    _guard: InFlightGuard,
}

pub struct SessionScheduler {
    lock: Mutex<()>,
    wake: Notify,
    wake_sem: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    #[cfg(test)]
    clock_override: Mutex<Option<i64>>,
}

impl Default for SessionScheduler {
    fn default() -> Self {
        Self {
            lock: Mutex::new(()),
            wake: Notify::new(),
            wake_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_SCHEDULE_WAKES)),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            #[cfg(test)]
            clock_override: Mutex::new(None),
        }
    }
}

impl SessionScheduler {
    pub fn now(&self) -> i64 {
        #[cfg(test)]
        if let Some(t) = *self.clock_override.lock().unwrap() {
            return t;
        }
        now_ms()
    }

    #[cfg(test)]
    pub fn set_test_clock(&self, ms: Option<i64>) {
        *self.clock_override.lock().unwrap() = ms;
    }

    fn enrich(&self, mut s: SessionSchedule, now: i64) -> SessionSchedule {
        s.next_run_at_iso = s.next_run_at.and_then(cron::format_local_iso);
        s.host_timezone = Some(cron::local_timezone_label(now));
        s
    }

    pub fn preview(&self, input: PreviewScheduleInput) -> Result<SchedulePreviewResult> {
        let now = self.now();
        let host_timezone = cron::local_timezone_label(now);
        let has_cron = input.cron.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_once = input.delay_seconds.is_some() || input.run_at.is_some();
        if has_cron && has_once {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.conflictingTrigger",
                "Specify either `cron` or a one-shot trigger (`delaySeconds` / `runAt`), not both",
            )
            .into());
        }
        if !has_cron && !has_once {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.missingTrigger",
                "Missing schedule trigger: provide `cron`, `delaySeconds`, or `runAt`",
            )
            .into());
        }
        if has_cron {
            let expr = input.cron.as_deref().unwrap().trim().to_string();
            let parsed = parse_cron(&expr)?;
            let count = input.count.unwrap_or(3).clamp(1, 10);
            let next_runs = parsed.preview_ms(now, count);
            if next_runs.is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.cronNoUpcomingRun",
                    format!("Cron expression has no upcoming run: {expr}"),
                )
                .param("expr", expr)
                .into());
            }
            let next_runs_iso = next_runs
                .iter()
                .filter_map(|&ms| cron::format_local_iso(ms))
                .collect();
            let min_gap_secs = parsed.min_gap_secs(now, 6);
            return Ok(SchedulePreviewResult {
                kind: SessionScheduleKind::Cron,
                cron_expr: Some(expr),
                next_runs,
                next_runs_iso,
                host_timezone,
                min_gap_secs,
            });
        }

        if input.delay_seconds.is_some() && input.run_at.is_some() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.conflictingTrigger",
                "Specify either `delaySeconds` or `runAt`, not both",
            )
            .into());
        }
        let target = if let Some(delay) = input.delay_seconds {
            if delay < MIN_ONCE_DELAY_SECS {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.delayTooShort",
                    format!("`delaySeconds` must be at least {MIN_ONCE_DELAY_SECS} seconds"),
                )
                .param("minSeconds", MIN_ONCE_DELAY_SECS)
                .into());
            }
            now.saturating_add(delay.saturating_mul(1000))
        } else {
            let ms = parse_timestamp_value(input.run_at.as_ref().unwrap(), "runAt")?;
            if ms <= now {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.runAtInPast",
                    "`runAt` must be in the future",
                )
                .into());
            }
            ms
        };
        let next_runs_iso = cron::format_local_iso(target).into_iter().collect();
        Ok(SchedulePreviewResult {
            kind: SessionScheduleKind::Once,
            cron_expr: None,
            next_runs: vec![target],
            next_runs_iso,
            host_timezone,
            min_gap_secs: None,
        })
    }

    pub fn list(&self, hub: &Hub, session_id: Option<&str>) -> Result<Vec<SessionSchedule>> {
        let now = self.now();
        if let Some(sid) = session_id {
            let info = hub.info(sid)?;
            ensure_eligible_session(&info)?;
        }
        let rows = hub.store.list_session_schedules(session_id)?;
        Ok(rows.into_iter().map(|s| self.enrich(s, now)).collect())
    }

    pub fn get(&self, hub: &Hub, id: &str) -> Result<SessionSchedule> {
        let now = self.now();
        let s = hub.store.get_session_schedule(id)?.ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "schedule.notFound",
                format!("Scheduled task not found: {id}"),
            )
            .param("id", id)
        })?;
        Ok(self.enrich(s, now))
    }

    pub fn runs(&self, hub: &Hub, schedule_id: &str, limit: usize) -> Result<Vec<SessionScheduleRun>> {
        let _ = self.get(hub, schedule_id)?;
        hub.store.list_session_schedule_runs(schedule_id, limit)
    }

    pub fn create(&self, hub: &Hub, input: CreateScheduleInput) -> Result<CreateScheduleOutput> {
        let info = hub.info(&input.session_id)?;
        ensure_eligible_session(&info)?;
        let prompt = validate_prompt(&input.prompt)?;
        let name = normalize_name(input.name.as_deref(), &prompt);
        let now = self.now();
        let host_timezone = cron::local_timezone_label(now);

        let has_cron = input.cron.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_once = input.delay_seconds.is_some() || input.run_at.is_some();
        if has_cron && has_once {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.conflictingTrigger",
                "Specify either `cron` or a one-shot trigger (`delaySeconds` / `runAt`), not both",
            )
            .into());
        }
        if !has_cron && !has_once {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.missingTrigger",
                "Missing schedule trigger: provide `cron`, `delaySeconds`, or `runAt`",
            )
            .into());
        }
        if input.delay_seconds.is_some() && input.run_at.is_some() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.conflictingTrigger",
                "Specify either `delaySeconds` or `runAt`, not both",
            )
            .into());
        }

        let expires_at = match input.expires_at.as_ref() {
            Some(v) if !v.is_null() => {
                let ts = parse_timestamp_value(v, "expiresAt")?;
                if ts <= now {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "schedule.expiresAtInPast",
                        "`expiresAt` must be in the future",
                    )
                    .into());
                }
                Some(ts)
            }
            _ => None,
        };

        let mut warnings = Vec::new();
        let (kind, cron_expr, next_run_at, default_overlap, max_runs) = if has_cron {
            let expr = input.cron.as_deref().unwrap().trim().to_string();
            let parsed = parse_cron(&expr)?;
            let next = parsed.next_ms(now).ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.cronNoUpcomingRun",
                    format!("Cron expression has no upcoming run: {expr}"),
                )
                .param("expr", expr.clone())
            })?;
            if let Some(exp) = expires_at {
                if next > exp {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "schedule.nextRunAfterExpiry",
                        "The next cron run falls after `expiresAt`",
                    )
                    .into());
                }
            }
            if let Some(gap) = parsed.min_gap_secs(now, 6) {
                if gap < HIGH_FREQ_CRON_WARN_SECS && input.max_runs.is_none() && expires_at.is_none()
                {
                    warnings.push(
                        "High-frequency cron (< 5 min interval) has no maxRuns or expiresAt; consider setting a limit to avoid excessive token usage.".into(),
                    );
                }
            }
            if let Some(mr) = input.max_runs {
                if mr == 0 {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "schedule.invalidMaxRuns",
                        "`maxRuns` must be at least 1",
                    )
                    .into());
                }
            }
            (
                SessionScheduleKind::Cron,
                Some(expr),
                Some(next),
                ScheduleOverlapPolicy::Skip,
                input.max_runs,
            )
        } else {
            let target = if let Some(delay) = input.delay_seconds {
                if delay < MIN_ONCE_DELAY_SECS {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "schedule.delayTooShort",
                        format!("`delaySeconds` must be at least {MIN_ONCE_DELAY_SECS} seconds"),
                    )
                    .param("minSeconds", MIN_ONCE_DELAY_SECS)
                    .into());
                }
                now.saturating_add(delay.saturating_mul(1000))
            } else {
                let ts = parse_timestamp_value(input.run_at.as_ref().unwrap(), "runAt")?;
                if ts <= now {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "schedule.runAtInPast",
                        "`runAt` must be in the future",
                    )
                    .into());
                }
                ts
            };
            if let Some(exp) = expires_at {
                if target > exp {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "schedule.nextRunAfterExpiry",
                        "Scheduled `runAt` falls after `expiresAt`",
                    )
                    .into());
                }
            }
            (
                SessionScheduleKind::Once,
                None,
                Some(target),
                ScheduleOverlapPolicy::Queue,
                Some(1),
            )
        };

        if matches!(
            info.permission_mode.as_deref().unwrap_or("default"),
            "default" | "acceptEdits" | "plan"
        ) {
            let mode = info.permission_mode.as_deref().unwrap_or("default");
            warnings.push(format!(
                "Session permissionMode is `{mode}`; unattended scheduled runs that require tool approval may pause at WaitingPermission until approved or idle-released."
            ));
        }

        let enabled = input.enabled.unwrap_or(true);
        let sched = {
            let _g = self.lock.lock().unwrap();
            let sess_count = hub.store.count_session_schedules(Some(&input.session_id))?;
            if sess_count >= MAX_SCHEDULES_PER_SESSION {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "schedule.sessionLimitReached",
                    format!(
                        "Session schedule limit reached (max {MAX_SCHEDULES_PER_SESSION} per session)"
                    ),
                )
                .param("max", MAX_SCHEDULES_PER_SESSION as i64)
                .into());
            }
            let host_count = hub.store.count_session_schedules(None)?;
            if host_count >= MAX_SCHEDULES_HOST {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "schedule.hostLimitReached",
                    format!("Host schedule limit reached (max {MAX_SCHEDULES_HOST})"),
                )
                .param("max", MAX_SCHEDULES_HOST as i64)
                .into());
            }
            let id = format!("sch_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            let s = SessionSchedule {
                id,
                session_id: input.session_id.clone(),
                name,
                prompt,
                kind,
                cron_expr,
                overlap_policy: input.overlap_policy.unwrap_or(default_overlap),
                enabled,
                paused_reason: if enabled { None } else { Some("user".into()) },
                max_runs,
                run_count: 0,
                consecutive_errors: 0,
                expires_at,
                next_run_at: if enabled { next_run_at } else { None },
                next_run_at_iso: None,
                last_run_at: None,
                last_status: None,
                last_error: None,
                created_by: input.created_by,
                created_at: now,
                updated_at: now,
                host_timezone: None,
            };
            hub.store.save_session_schedule(&s)?;
            s
        };

        self.sync_session_state(hub, &sched.session_id);
        self.wake.notify_one();
        Ok(CreateScheduleOutput {
            schedule: self.enrich(sched, now),
            warnings,
            host_timezone,
        })
    }

    pub fn update(&self, hub: &Hub, input: UpdateScheduleInput) -> Result<SessionSchedule> {
        let now = self.now();
        let updated = {
            let _g = self.lock.lock().unwrap();
            let mut s = hub.store.get_session_schedule(&input.id)?.ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "schedule.notFound",
                    format!("Scheduled task not found: {}", input.id),
                )
                .param("id", input.id.clone())
            })?;
            let info = hub.info(&s.session_id)?;
            ensure_eligible_session(&info)?;

            if let Some(ref p) = input.prompt {
                s.prompt = validate_prompt(p)?;
            }
            if let Some(ref n) = input.name {
                s.name = normalize_name(Some(n), &s.prompt);
            }
            if let Some(op) = input.overlap_policy {
                s.overlap_policy = op;
            }
            if let Some(exp_opt) = input.expires_at {
                s.expires_at = match exp_opt {
                    None => None,
                    Some(v) if v.is_null() => None,
                    Some(v) => {
                        let ts = parse_timestamp_value(&v, "expiresAt")?;
                        if ts <= now {
                            return Err(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "schedule.expiresAtInPast",
                                "`expiresAt` must be in the future",
                            )
                            .into());
                        }
                        Some(ts)
                    }
                };
            }

            let has_cron = input.cron.as_deref().is_some_and(|c| !c.trim().is_empty());
            let has_once = input.delay_seconds.is_some() || input.run_at.is_some();
            if has_cron && has_once {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.conflictingTrigger",
                    "Specify either `cron` or a one-shot trigger (`delaySeconds` / `runAt`), not both",
                )
                .into());
            }
            if input.delay_seconds.is_some() && input.run_at.is_some() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.conflictingTrigger",
                    "Specify either `delaySeconds` or `runAt`, not both",
                )
                .into());
            }

            let mut trigger_changed = false;
            if has_cron {
                let expr = input.cron.as_deref().unwrap().trim().to_string();
                let parsed = parse_cron(&expr)?;
                let next = parsed.next_ms(now).ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "schedule.cronNoUpcomingRun",
                        format!("Cron expression has no upcoming run: {expr}"),
                    )
                    .param("expr", expr.clone())
                })?;
                if s.kind == SessionScheduleKind::Once {
                    s.max_runs = None;
                    s.run_count = 0;
                }
                s.kind = SessionScheduleKind::Cron;
                s.cron_expr = Some(expr);
                s.next_run_at = Some(next);
                trigger_changed = true;
            } else if has_once {
                let target = if let Some(delay) = input.delay_seconds {
                    if delay < MIN_ONCE_DELAY_SECS {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "schedule.delayTooShort",
                            format!("`delaySeconds` must be at least {MIN_ONCE_DELAY_SECS} seconds"),
                        )
                        .param("minSeconds", MIN_ONCE_DELAY_SECS)
                        .into());
                    }
                    now.saturating_add(delay.saturating_mul(1000))
                } else {
                    let ts = parse_timestamp_value(input.run_at.as_ref().unwrap(), "runAt")?;
                    if ts <= now {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "schedule.runAtInPast",
                            "`runAt` must be in the future",
                        )
                        .into());
                    }
                    ts
                };
                s.kind = SessionScheduleKind::Once;
                s.cron_expr = None;
                s.max_runs = Some(1);
                s.run_count = 0;
                s.next_run_at = Some(target);
                trigger_changed = true;
            }

            if let Some(mr_opt) = input.max_runs {
                if s.kind == SessionScheduleKind::Once {
                    s.max_runs = Some(1);
                } else {
                    if let Some(mr) = mr_opt {
                        if mr == 0 {
                            return Err(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "schedule.invalidMaxRuns",
                                "`maxRuns` must be at least 1",
                            )
                            .into());
                        }
                    }
                    s.max_runs = mr_opt;
                }
            }

            if let Some(want_enabled) = input.enabled {
                if want_enabled {
                    s.enabled = true;
                    s.paused_reason = None;
                    s.consecutive_errors = 0;
                    if let Some(exp) = s.expires_at {
                        if exp <= now {
                            return Err(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "schedule.expiresAtInPast",
                                "Cannot enable a schedule whose `expiresAt` has already passed",
                            )
                            .into());
                        }
                    }
                    match s.kind {
                        SessionScheduleKind::Cron => {
                            if let Some(mr) = s.max_runs {
                                if s.run_count >= mr {
                                    s.run_count = 0;
                                }
                            }
                            let expr = s.cron_expr.as_deref().unwrap_or("");
                            let parsed = parse_cron(expr)?;
                            s.next_run_at = parsed.next_ms(now);
                            if s.next_run_at.is_none() {
                                return Err(AppError::coded(
                                    error_codes::INVALID_PARAMS,
                                    "schedule.cronNoUpcomingRun",
                                    format!("Cron expression has no upcoming run: {expr}"),
                                )
                                .param("expr", expr)
                                .into());
                            }
                        }
                        SessionScheduleKind::Once => {
                            if s.run_count >= 1 {
                                s.run_count = 0;
                            }
                            if s.next_run_at.is_none_or(|t| t <= now) {
                                return Err(AppError::coded(
                                    error_codes::INVALID_PARAMS,
                                    "schedule.runAtInPast",
                                    "One-shot schedule has no future run time; provide a new `runAt` or `delaySeconds`, or use Run Now",
                                )
                                .into());
                            }
                        }
                    }
                } else {
                    if s.enabled {
                        s.paused_reason = Some("user".into());
                    }
                    s.enabled = false;
                    s.next_run_at = None;
                }
            } else if trigger_changed && !s.enabled {
                // Keep paused if caller didn't explicitly re-enable
                s.next_run_at = None;
            }

            if s.enabled {
                if let (Some(next), Some(exp)) = (s.next_run_at, s.expires_at) {
                    if next > exp {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "schedule.nextRunAfterExpiry",
                            "Next scheduled run falls after `expiresAt`",
                        )
                        .into());
                    }
                }
            }

            s.updated_at = now.max(s.updated_at.saturating_add(1));
            hub.store.save_session_schedule(&s)?;
            s
        };

        if !updated.enabled {
            hub.remove_queued_schedule(&updated.session_id, Some(&updated.id));
        }
        self.sync_session_state(hub, &updated.session_id);
        self.wake.notify_one();
        Ok(self.enrich(updated, now))
    }

    pub fn delete(&self, hub: &Hub, id: &str) -> Result<SessionSchedule> {
        let existing = {
            let _g = self.lock.lock().unwrap();
            let s = hub.store.get_session_schedule(id)?.ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "schedule.notFound",
                    format!("Scheduled task not found: {id}"),
                )
                .param("id", id)
            })?;
            hub.store.delete_session_schedule(id)?;
            s
        };
        hub.remove_queued_schedule(&existing.session_id, Some(&existing.id));
        self.sync_session_state(hub, &existing.session_id);
        self.wake.notify_one();
        Ok(existing)
    }

    /// Pause all active schedules on a session when it is adopted by a Bot (`session.setBot`).
    pub fn pause_for_bot_adoption(&self, hub: &Hub, session_id: &str) {
        let now = self.now();
        let changed = {
            let _g = self.lock.lock().unwrap();
            let Ok(list) = hub.store.list_session_schedules(Some(session_id)) else {
                return;
            };
            let mut any = false;
            for mut s in list {
                if s.enabled {
                    s.enabled = false;
                    s.paused_reason = Some("adopted_by_bot".into());
                    s.next_run_at = None;
                    s.updated_at = now.max(s.updated_at.saturating_add(1));
                    let _ = hub.store.save_session_schedule(&s);
                    any = true;
                }
            }
            any
        };
        hub.remove_queued_schedule(session_id, None);
        if changed {
            self.sync_session_state(hub, session_id);
            self.wake.notify_one();
        }
    }

    /// Manually trigger a scheduled task immediately (UI RPC `session.schedules.runNow`).
    pub async fn run_now(&self, hub: &Arc<Hub>, id: &str) -> Result<SessionScheduleRun> {
        let now = self.now();
        let claimed = {
            let _g = self.lock.lock().unwrap();
            let s = hub.store.get_session_schedule(id)?.ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "schedule.notFound",
                    format!("Scheduled task not found: {id}"),
                )
                .param("id", id)
            })?;
            let info = hub.info(&s.session_id)?;
            ensure_eligible_session(&info)?;
            let mut flt = self.in_flight.lock().unwrap();
            if !flt.insert(s.id.clone()) {
                return Err(AppError::busy(
                    "schedule.alreadyRunning",
                    "This scheduled task is currently being dispatched",
                )
                .into());
            }
            let guard = InFlightGuard {
                set: self.in_flight.clone(),
                id: s.id.clone(),
            };
            let claimed_updated_at = s.updated_at;
            let claimed_next_run_at = s.next_run_at;
            ClaimedDispatch {
                run_no: s.run_count.saturating_add(1),
                schedule: s,
                scheduled_at: now,
                claimed_updated_at,
                claimed_next_run_at,
                manual: true,
                effective_overlap: ScheduleOverlapPolicy::Queue,
                _guard: guard,
            }
        };
        let run = self.execute_claimed(hub, claimed).await;
        Ok(run)
    }

    /// Reconcile persisted schedules on daemon startup: clean up orphans, pause Bot-adopted ones,
    /// handle expired entries, and fast-forward stale misfires without burst-firing.
    pub fn reconcile_on_startup(&self, hub: &Hub) {
        let now = self.now();
        let mut touched_sessions: HashSet<String> = HashSet::new();
        {
            let _g = self.lock.lock().unwrap();
            let Ok(all) = hub.store.list_session_schedules(None) else {
                return;
            };
            for mut s in all {
                match hub.info(&s.session_id) {
                    Err(_) => {
                        let _ = hub.store.delete_session_schedule(&s.id);
                        continue;
                    }
                    Ok(info) if info.bot.is_some() => {
                        if s.enabled {
                            s.enabled = false;
                            s.paused_reason = Some("adopted_by_bot".into());
                            s.next_run_at = None;
                            s.updated_at = now;
                            let _ = hub.store.save_session_schedule(&s);
                            touched_sessions.insert(s.session_id.clone());
                        }
                        continue;
                    }
                    Ok(_) => {}
                }
                if !s.enabled {
                    continue;
                }
                if self.reconcile_schedule_locked(hub, &mut s, now) {
                    touched_sessions.insert(s.session_id.clone());
                }
            }
        }
        for sid in touched_sessions {
            self.sync_session_state(hub, &sid);
        }
        self.wake.notify_one();
    }

    /// Reconcile one enabled schedule for expiry or misfire window exceeded.
    /// Returns `true` if modified and saved.
    fn reconcile_schedule_locked(&self, hub: &Hub, s: &mut SessionSchedule, now: i64) -> bool {
        if let Some(exp) = s.expires_at {
            if exp <= now {
                s.enabled = false;
                s.paused_reason = Some("expired".into());
                s.next_run_at = None;
                s.updated_at = now;
                let _ = hub.store.save_session_schedule(s);
                return true;
            }
        }
        let Some(due_at) = s.next_run_at else {
            // Enabled but missing next_run_at: recompute for cron (respecting expires_at), disable for once
            if s.kind == SessionScheduleKind::Cron {
                let next = s
                    .cron_expr
                    .as_deref()
                    .and_then(|e| parse_cron(e).ok())
                    .and_then(|c| c.next_ms(now));
                match (next, s.expires_at) {
                    (Some(n), Some(exp)) if n > exp => {
                        s.enabled = false;
                        s.paused_reason = Some("expired".into());
                        s.next_run_at = None;
                    }
                    (Some(n), _) => {
                        s.next_run_at = Some(n);
                    }
                    (None, _) => {
                        s.enabled = false;
                        s.paused_reason = Some("completed".into());
                        s.next_run_at = None;
                    }
                }
            } else {
                s.enabled = false;
                s.paused_reason = Some("completed".into());
            }
            s.updated_at = now.max(s.updated_at.saturating_add(1));
            let _ = hub.store.save_session_schedule(s);
            return true;
        };
        if due_at > now {
            return false;
        }
        let overdue = now.saturating_sub(due_at);
        match s.kind {
            SessionScheduleKind::Cron if overdue > CRON_MISFIRE_GRACE_MS => {
                let run = SessionScheduleRun {
                    id: format!("run_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                    schedule_id: s.id.clone(),
                    session_id: s.session_id.clone(),
                    scheduled_at: due_at,
                    triggered_at: now,
                    status: "missed".into(),
                    reason: Some("misfire_window_exceeded".into()),
                    manual: false,
                };
                let _ = hub.store.insert_session_schedule_run(&run, KEEP_RUNS_PER_SCHEDULE);
                let next = s
                    .cron_expr
                    .as_deref()
                    .and_then(|e| parse_cron(e).ok())
                    .and_then(|c| c.next_ms(now));
                s.last_run_at = Some(now);
                s.last_status = Some("missed".into());
                s.last_error = None;
                match (next, s.expires_at) {
                    (Some(n), Some(exp)) if n > exp => {
                        s.enabled = false;
                        s.paused_reason = Some("expired".into());
                        s.next_run_at = None;
                    }
                    (Some(n), _) => {
                        s.next_run_at = Some(n);
                    }
                    (None, _) => {
                        s.enabled = false;
                        s.paused_reason = Some("completed".into());
                        s.next_run_at = None;
                    }
                }
                s.updated_at = now;
                let _ = hub.store.save_session_schedule(s);
                true
            }
            SessionScheduleKind::Once if overdue > ONCE_MISFIRE_GRACE_MS => {
                let run = SessionScheduleRun {
                    id: format!("run_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                    schedule_id: s.id.clone(),
                    session_id: s.session_id.clone(),
                    scheduled_at: due_at,
                    triggered_at: now,
                    status: "missed".into(),
                    reason: Some("misfire_window_exceeded".into()),
                    manual: false,
                };
                let _ = hub.store.insert_session_schedule_run(&run, KEEP_RUNS_PER_SCHEDULE);
                s.enabled = false;
                s.paused_reason = Some("missed".into());
                s.next_run_at = None;
                s.last_run_at = Some(now);
                s.last_status = Some("missed".into());
                s.last_error = None;
                s.updated_at = now;
                let _ = hub.store.save_session_schedule(s);
                true
            }
            _ => false,
        }
    }

    /// Claim all currently due schedules and return their dispatch payloads + next sleep duration.
    fn claim_due(&self, hub: &Hub) -> (Vec<ClaimedDispatch>, u64) {
        let now = self.now();
        let mut claimed = Vec::new();
        let mut touched_sessions: HashSet<String> = HashSet::new();
        let mut soonest_next: Option<i64> = None;

        {
            let _g = self.lock.lock().unwrap();
            let Ok(enabled_list) = hub.store.list_enabled_session_schedules() else {
                return (vec![], TICK_MAX_SLEEP_MS);
            };
            let mut flt = self.in_flight.lock().unwrap();
            for mut s in enabled_list {
                // Skip schedules already being dispatched before reconciling so a concurrent tick
                // never clobbers an in-flight Cron (next_run_at == None near expiry) or Once boundary.
                if flt.contains(&s.id) {
                    continue;
                }
                if self.reconcile_schedule_locked(hub, &mut s, now) {
                    touched_sessions.insert(s.session_id.clone());
                }
                if !s.enabled {
                    continue;
                }
                let Some(due_at) = s.next_run_at else {
                    continue;
                };
                if due_at > now {
                    soonest_next = Some(soonest_next.map_or(due_at, |cur| cur.min(due_at)));
                    continue;
                }
                if !flt.insert(s.id.clone()) {
                    continue;
                }
                let guard = InFlightGuard {
                    set: self.in_flight.clone(),
                    id: s.id.clone(),
                };

                // Two-phase claim: `in_flight` guarantees no concurrent double-fire of this schedule.
                // For `cron`, advance `next_run_at` atomically now; for `once`, defer terminal disable
                // to `finish_dispatch` so recoverable skips/failures can back off cleanly without
                // tight-looping or burning the one-shot slot prematurely.
                let snapshot = s.clone();
                let mut claimed_updated_at = snapshot.updated_at;
                if s.kind == SessionScheduleKind::Cron {
                    let next = s
                        .cron_expr
                        .as_deref()
                        .and_then(|e| parse_cron(e).ok())
                        .and_then(|c| c.next_ms(now));
                    match (next, s.expires_at) {
                        (Some(n), Some(exp)) if n > exp => {
                            s.next_run_at = None;
                        }
                        (Some(n), _) => {
                            s.next_run_at = Some(n);
                            soonest_next = Some(soonest_next.map_or(n, |cur| cur.min(n)));
                        }
                        (None, _) => {
                            s.next_run_at = None;
                        }
                    }
                    s.updated_at = now.max(s.updated_at.saturating_add(1));
                    claimed_updated_at = s.updated_at;
                    let _ = hub.store.save_session_schedule(&s);
                    touched_sessions.insert(s.session_id.clone());
                }

                let claimed_next_run_at = s.next_run_at;
                claimed.push(ClaimedDispatch {
                    run_no: snapshot.run_count.saturating_add(1),
                    effective_overlap: snapshot.overlap_policy,
                    schedule: snapshot,
                    scheduled_at: due_at,
                    claimed_updated_at,
                    claimed_next_run_at,
                    manual: false,
                    _guard: guard,
                });
            }
        }

        for sid in touched_sessions {
            self.sync_session_state(hub, &sid);
        }

        let sleep_ms = match soonest_next {
            Some(t) => t.saturating_sub(now).clamp(100, TICK_MAX_SLEEP_MS as i64) as u64,
            None => TICK_MAX_SLEEP_MS,
        };
        (claimed, sleep_ms)
    }

    async fn execute_claimed(&self, hub: &Arc<Hub>, item: ClaimedDispatch) -> SessionScheduleRun {
        let permit = self.wake_sem.clone().acquire_owned().await.ok();

        // Re-validate after acquiring wake_sem: if the schedule was deleted, paused, or edited
        // while queued behind other wakes, abort without delivering stale payloads or leaking runs.
        let stale_reason = {
            let _g = self.lock.lock().unwrap();
            match hub.store.get_session_schedule(&item.schedule.id) {
                Ok(Some(cur)) => {
                    if !item.manual && (!cur.enabled || cur.updated_at != item.claimed_updated_at) {
                        Some("stale_dispatch")
                    } else {
                        None
                    }
                }
                _ => Some("deleted"),
            }
        };
        if let Some(reason) = stale_reason {
            let run = SessionScheduleRun {
                id: format!("run_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                schedule_id: item.schedule.id.clone(),
                session_id: item.schedule.session_id.clone(),
                scheduled_at: item.scheduled_at,
                triggered_at: self.now(),
                status: "skipped".into(),
                reason: Some(reason.into()),
                manual: item.manual,
            };
            drop(permit);
            drop(item);
            return run;
        }

        let text = format_schedule_message(&item.schedule, item.run_no, item.scheduled_at);
        let hub_c = hub.clone();
        let sid = item.schedule.session_id.clone();
        let sched_id = item.schedule.id.clone();
        let overlap = item.effective_overlap;

        let outcome = match tokio::task::spawn_blocking(move || {
            hub_c.deliver_scheduled(&sid, &sched_id, &text, overlap)
        })
        .await
        {
            Ok(out) => out,
            Err(e) => ScheduledDeliverOutcome::Failed(format!("Scheduler task panicked: {e}")),
        };
        drop(permit);

        self.finish_dispatch(hub, item, outcome)
    }

    fn finish_dispatch(
        &self,
        hub: &Hub,
        item: ClaimedDispatch,
        outcome: ScheduledDeliverOutcome,
    ) -> SessionScheduleRun {
        let now = self.now();
        let (status, reason, is_error, counts_as_run) = match &outcome {
            ScheduledDeliverOutcome::Sent => ("sent", None, false, true),
            ScheduledDeliverOutcome::Queued => ("queued", None, false, true),
            ScheduledDeliverOutcome::Skipped(r) => ("skipped", Some(r.clone()), false, false),
            ScheduledDeliverOutcome::Failed(e) => ("failed", Some(e.clone()), true, false),
        };

        let run = SessionScheduleRun {
            id: format!("run_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
            schedule_id: item.schedule.id.clone(),
            session_id: item.schedule.session_id.clone(),
            scheduled_at: item.scheduled_at,
            triggered_at: now,
            status: status.into(),
            reason: reason.clone(),
            manual: item.manual,
        };

        let mut circuit_tripped: Option<(String, String, String)> = None;
        let session_id = item.schedule.session_id.clone();
        let mut schedule_still_exists = false;

        {
            let _g = self.lock.lock().unwrap();
            // Confirm schedule still exists BEFORE persisting run history so concurrent delete
            // never leaves orphan rows in `session_schedule_runs`.
            if let Ok(Some(mut s)) = hub.store.get_session_schedule(&item.schedule.id) {
                schedule_still_exists = true;
                let _ = hub.store.insert_session_schedule_run(&run, KEEP_RUNS_PER_SCHEDULE);
                let mutated_in_flight = s.updated_at != item.claimed_updated_at;
                // A metadata-only edit (name/prompt/overlapPolicy/maxRuns/expiresAt) on an in-flight
                // Once or Cron schedule leaves its timing slot unchanged; still apply run accounting
                // (run_count, consecutive_errors, last_run_at, last_status, max_runs/expiry disable)
                // so edits during delivery never skip accounting or allow double-fires / max_runs bypass.
                let same_once_slot = !item.manual
                    && s.kind == SessionScheduleKind::Once
                    && item.schedule.kind == SessionScheduleKind::Once
                    && s.enabled
                    && s.next_run_at == Some(item.scheduled_at);
                let same_cron_slot = !item.manual
                    && s.kind == SessionScheduleKind::Cron
                    && item.schedule.kind == SessionScheduleKind::Cron
                    && s.enabled
                    && s.cron_expr == item.schedule.cron_expr
                    && s.next_run_at == item.claimed_next_run_at;
                if !mutated_in_flight || same_once_slot || same_cron_slot {
                    s.last_run_at = Some(now);
                    s.last_status = Some(status.into());
                    if is_error {
                        s.last_error = reason.clone();
                        if !item.manual {
                            s.consecutive_errors = s.consecutive_errors.saturating_add(1);
                        }
                        if !item.manual && s.consecutive_errors >= MAX_CONSECUTIVE_ERRORS && s.enabled {
                            s.enabled = false;
                            s.paused_reason = Some("consecutive_errors".into());
                            s.next_run_at = None;
                            circuit_tripped = Some((
                                s.session_id.clone(),
                                s.name.clone(),
                                reason.clone().unwrap_or_default(),
                            ));
                        }
                    } else {
                        s.last_error = None;
                        if counts_as_run {
                            s.consecutive_errors = 0;
                            s.run_count = s.run_count.saturating_add(1);
                        }
                    }

                    if !item.manual {
                        match s.kind {
                            SessionScheduleKind::Cron => {
                                if let Some(mr) = s.max_runs {
                                    if s.run_count >= mr && s.enabled {
                                        s.enabled = false;
                                        s.paused_reason = Some("completed".into());
                                        s.next_run_at = None;
                                    }
                                }
                                if s.enabled && s.next_run_at.is_none() {
                                    let expired_by_limit = s.expires_at.is_some_and(|exp| {
                                        exp <= now
                                            || s.cron_expr
                                                .as_deref()
                                                .and_then(|e| parse_cron(e).ok())
                                                .and_then(|c| c.next_ms(now))
                                                .is_some_and(|n| n > exp)
                                    });
                                    s.enabled = false;
                                    s.paused_reason = Some(
                                        if expired_by_limit {
                                            "expired"
                                        } else {
                                            "completed"
                                        }
                                        .into(),
                                    );
                                }
                            }
                            SessionScheduleKind::Once => {
                                const ONCE_RETRY_BACKOFF_MS: i64 = 60_000;
                                let recoverable_skip = status == "skipped"
                                    && matches!(
                                        reason.as_deref(),
                                        Some("rate_limited" | "busy_transition")
                                    );
                                if counts_as_run {
                                    s.enabled = false;
                                    s.paused_reason = Some("completed".into());
                                    s.next_run_at = None;
                                } else if (recoverable_skip || is_error) && s.enabled {
                                    let retry_at = now.saturating_add(ONCE_RETRY_BACKOFF_MS);
                                    let skip_streak = if recoverable_skip {
                                        hub.store
                                            .list_session_schedule_runs(&s.id, 30)
                                            .map(|rs| {
                                                rs.iter()
                                                    .filter(|r| !r.manual)
                                                    .take_while(|r| r.status == "skipped")
                                                    .count()
                                            })
                                            .unwrap_or(0)
                                    } else {
                                        0
                                    };
                                    let within_grace = retry_at.saturating_sub(item.scheduled_at)
                                        <= ONCE_MISFIRE_GRACE_MS
                                        && skip_streak < 15;
                                    let within_expiry = s.expires_at.map_or(true, |exp| retry_at <= exp);
                                    if within_grace && within_expiry {
                                        s.next_run_at = Some(retry_at);
                                    } else {
                                        s.enabled = false;
                                        s.paused_reason = Some(
                                            if is_error { "failed" } else { "missed" }.into(),
                                        );
                                        s.next_run_at = None;
                                    }
                                } else if s.enabled {
                                    // Only mark terminal reason when not already disabled by the
                                    // consecutive-error circuit breaker above.
                                    s.enabled = false;
                                    s.paused_reason = Some(
                                        if is_error { "failed" } else { "skipped" }.into(),
                                    );
                                    s.next_run_at = None;
                                }
                            }
                        }
                    }

                    s.updated_at = now.max(s.updated_at.saturating_add(1));
                    let _ = hub.store.save_session_schedule(&s);
                }
            }
        }
        // Release `in_flight` guard strictly after persisting state and before notifying waiters.
        drop(item);

        if let Some((sid, name, cause)) = circuit_tripped {
            let detail = ErrorDetail::new("schedule.pausedConsecutiveErrors")
                .param("name", name.clone())
                .param("count", MAX_CONSECUTIVE_ERRORS as i64)
                .param("cause", cause.clone());
            hub.desktop_event(
                &sid,
                EventBody::system_coded(
                    detail,
                    format!(
                        "Scheduled task \"{name}\" was paused after {MAX_CONSECUTIVE_ERRORS} consecutive errors: {cause}"
                    ),
                ),
            );
        }

        if schedule_still_exists {
            self.sync_session_state(hub, &session_id);
        }
        self.wake.notify_one();
        run
    }

    /// Run one deterministic tick: claim due schedules and await their dispatches to completion.
    /// Returns the list of `SessionScheduleRun` executed in this tick.
    #[cfg(test)]
    pub async fn tick_once(&self, hub: &Arc<Hub>) -> Vec<SessionScheduleRun> {
        let (claimed, _) = self.claim_due(hub);
        let mut runs = Vec::with_capacity(claimed.len());
        for item in claimed {
            runs.push(self.execute_claimed(hub, item).await);
        }
        runs
    }

    /// Spawn the background scheduler loop on `hub`, tied to `hub.shutdown.notified()`.
    pub fn start(hub: Arc<Hub>) {
        hub.schedules.reconcile_on_startup(&hub);
        tokio::spawn(async move {
            loop {
                let (claimed, sleep_ms) = hub.schedules.claim_due(&hub);
                for item in claimed {
                    let h = hub.clone();
                    tokio::spawn(async move {
                        h.schedules.execute_claimed(&h, item).await;
                    });
                }
                tokio::select! {
                    _ = hub.shutdown.notified() => break,
                    _ = hub.schedules.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                }
            }
        });
    }

    /// Synchronize `SessionInfo.schedule_count` and `active_schedule_count` from `session_schedules`
    /// and broadcast `EV_SCHEDULES_UPDATED` (plus `EV_SESSION_UPDATED` if counts changed).
    pub fn sync_session_state(&self, hub: &Hub, session_id: &str) {
        let now = self.now();
        let Ok(rows) = hub.store.list_session_schedules(Some(session_id)) else {
            return;
        };
        let total_count = rows.len().min(u32::MAX as usize) as u32;
        let active_count = rows.iter().filter(|s| s.enabled).count().min(u32::MAX as usize) as u32;
        hub.set_schedule_counts(session_id, total_count, active_count);
        let enriched: Vec<SessionSchedule> = rows.into_iter().map(|s| self.enrich(s, now)).collect();
        hub.publish_global(
            methods::EV_SCHEDULES_UPDATED,
            json!({
                "sessionId": session_id,
                "schedules": enriched,
            }),
        );
    }
}

/// Parse an optional `ScheduleOverlapPolicy` string (`"skip"` | `"queue"`).
pub fn parse_overlap_policy(raw: Option<&str>) -> Result<Option<ScheduleOverlapPolicy>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => ScheduleOverlapPolicy::parse(s).map(Some).ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "schedule.invalidOverlapPolicy",
                format!("Invalid overlapPolicy `{s}` (expected `skip` or `queue`)"),
            )
            .param("value", s)
            .into()
        }),
    }
}

/// Extract a schedule ID from a `<yi-schedule ...>` message when `origin == Some("schedule")`.
pub fn schedule_id_from_message(text: &str) -> Option<String> {
    parse_schedule_envelope(text).map(|e| e.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrips_escaped_attributes_and_multiline_body() {
        let sched = SessionSchedule {
            id: "sch_0123456789".into(),
            session_id: "s-1".into(),
            name: "Daily \"CI\" <check> & report\nline2".into(),
            prompt: "Line 1\nLine 2 with <tags> & \"quotes\"".into(),
            kind: SessionScheduleKind::Cron,
            cron_expr: Some("0 9 * * 1-5".into()),
            overlap_policy: ScheduleOverlapPolicy::Skip,
            enabled: true,
            paused_reason: None,
            max_runs: None,
            run_count: 0,
            consecutive_errors: 0,
            expires_at: None,
            next_run_at: None,
            next_run_at_iso: None,
            last_run_at: None,
            last_status: None,
            last_error: None,
            created_by: "user".into(),
            created_at: 1,
            updated_at: 1,
            host_timezone: None,
        };
        let msg = format_schedule_message(&sched, 4, 1_766_480_400_000);
        assert!(!msg.lines().next().unwrap().contains("<check>"));
        let parsed = parse_schedule_envelope(&msg).expect("must parse");
        assert_eq!(parsed.id, "sch_0123456789");
        assert_eq!(parsed.name, "Daily \"CI\" <check> & report line2");
        assert_eq!(parsed.trigger, "cron");
        assert_eq!(parsed.expr.as_deref(), Some("0 9 * * 1-5"));
        assert_eq!(parsed.run, Some(4));
        assert_eq!(parsed.body, "Line 1\nLine 2 with <tags> & \"quotes\"");
    }

    #[test]
    fn unescape_does_not_double_decode() {
        assert_eq!(unescape_xml_attr("&amp;quot;&lt;a&gt;"), "&quot;<a>");
    }

    #[test]
    fn cron_error_key_maps_to_schedule_namespace() {
        let err = parse_cron("bad cron").unwrap_err();
        let app = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(
            app.detail.as_ref().map(|d| d.key.as_str()),
            Some("schedule.cronNeedsFiveFields")
        );
    }

    fn test_hub() -> Arc<Hub> {
        let dir = tempfile::tempdir().unwrap().keep();
        let accounts = Arc::new(crate::accounts::test_manager(dir.join("base"), dir.join("home")));
        let hub = Hub::with_accounts(
            crate::store::Store::open_memory().unwrap(),
            yi_proto::DaemonSettings::default(),
            accounts,
        );
        crate::hub::test_hold_launches(&hub);
        hub
    }

    fn seed_main_session(
        hub: &Arc<Hub>,
        id: &str,
        status: yi_proto::SessionStatus,
        mode: SessionMode,
        perm: Option<&str>,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<crate::adapters::AdapterCmd>> {
        let now = 1_766_480_000_000i64;
        let info = SessionInfo {
            id: id.into(),
            agent: yi_proto::AgentId::from_tool_kind(ToolKind::Claude, None),
            tool: ToolKind::Claude,
            mode,
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            title: String::new(),
            title_auto: false,
            status,
            external_id: Some("ext-1".into()),
            created_at: now,
            updated_at: now,
            last_process_error_at: None,
            last_seq: 0,
            pending_permissions: 0,
            usage: Default::default(),
            model: None,
            command: None,
            context_percent: None,
            permission_mode: perm.map(str::to_string),
            effort: None,
            model_config_options: vec![],
            model_config_pending: false,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: None,
            workspace_dir: None,
            side_chat: false,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: false,
            browser_use: false,
            browser_profile_id: None,
            pending: None,
            turn: None,
            bot: None,
            client_mcp: vec![],
            append_system_prompt: None,
            account_id: None,
            account_label: None,
            checkpoints: vec![],
            review: None,
            collab: None,
            worktree: None,
            browser: None,
            acp_agent_id: None,
            acp_agent_name: None,
            ai_dispatched: false,
            user_taken_over: false,
            active_schedule_count: 0,
            schedule_count: Some(0),
        };
        hub.store.save_session(&info).unwrap();
        hub.test_insert_session(info)
    }

    #[tokio::test]
    async fn cron_and_once_wakes_stopped_session_and_isolates_title_and_search() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-idle",
            yi_proto::SessionStatus::Exited,
            SessionMode::Structured,
            Some("default"),
        );
        // Simulate released idle process (no live adapter channel)
        hub.test_clear_cmd("s-idle");

        let created = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-idle".into(),
                    name: Some("Morning \"CI\" Check".into()),
                    prompt: "Inspect latest build failures".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap();
        assert_eq!(created.schedule.kind, SessionScheduleKind::Once);
        assert_eq!(created.schedule.overlap_policy, ScheduleOverlapPolicy::Queue);
        assert_eq!(hub.info("s-idle").unwrap().active_schedule_count, 1);
        assert!(
            created.warnings.iter().any(|w| w.contains("permissionMode")),
            "default permission mode must produce unattended warning"
        );

        // Advance clock to due time and tick
        hub.schedules.set_test_clock(Some(base_ms + 60_000));
        let runs = hub.schedules.tick_once(&hub).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "sent");

        // Verify relaunched adapter received `<yi-schedule-context>` + `<yi-schedule>`
        let launched = hub.test_take_held_launches();
        assert_eq!(launched.len(), 1, "stopped session must wake via launch");
        let mut rx = launched.into_iter().next().unwrap();
        let mut sent_prompt = None;
        while let Ok(cmd) = rx.try_recv() {
            if let crate::adapters::AdapterCmd::Send(p) = cmd {
                sent_prompt = Some(p.text);
            }
        }
        let sent_text = sent_prompt.expect("adapter must receive scheduled prompt");
        assert!(sent_text.contains("<yi-schedule-context>"), "{sent_text}");
        assert!(sent_text.contains("<yi-schedule "), "{sent_text}");
        assert!(sent_text.contains("Inspect latest build failures"), "{sent_text}");

        // Session title must NOT contain raw XML, and active_schedule_id must be tracked
        let info = hub.info("s-idle").unwrap();
        assert_eq!(info.title, "Morning \"CI\" Check");
        assert_eq!(info.active_schedule_count, 0, "one-shot completed");
        assert_eq!(
            hub.active_schedule_id("s-idle").as_deref(),
            Some(created.schedule.id.as_str())
        );

        // Scheduled messages must be excluded from user_message_search
        let search_hits = hub
            .store
            .search_user_message_sessions("Inspect latest build", yi_proto::SearchSessionScope::All, 10)
            .unwrap();
        assert!(search_hits.is_empty(), "origin=schedule must not pollute user_message_search");
    }

    #[tokio::test]
    async fn deliver_scheduled_respects_busy_rate_limit_terminal_queue_dedup_and_cancel_cleanup() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-busy",
            yi_proto::SessionStatus::Running,
            SessionMode::Structured,
            Some("bypass"),
        );

        // 1) Busy session + Skip -> skipped without error
        let out_skip = hub.deliver_scheduled(
            "s-busy",
            "sch_skip",
            "<yi-schedule id=\"sch_skip\" name=\"S\" trigger=\"cron\" run=\"1\">ping</yi-schedule>",
            ScheduleOverlapPolicy::Skip,
        );
        assert_eq!(out_skip, ScheduledDeliverOutcome::Skipped("session_busy".into()));

        // 2) Busy session + Queue -> queues once and deduplicates repeat trigger for same schedule_id
        let out_q1 = hub.deliver_scheduled(
            "s-busy",
            "sch_q",
            "<yi-schedule id=\"sch_q\" name=\"Q\" trigger=\"once\" run=\"1\">ping</yi-schedule>",
            ScheduleOverlapPolicy::Queue,
        );
        assert_eq!(out_q1, ScheduledDeliverOutcome::Queued);
        let out_q2 = hub.deliver_scheduled(
            "s-busy",
            "sch_q",
            "<yi-schedule id=\"sch_q\" name=\"Q\" trigger=\"once\" run=\"2\">ping</yi-schedule>",
            ScheduleOverlapPolicy::Queue,
        );
        assert_eq!(out_q2, ScheduledDeliverOutcome::Skipped("already_queued".into()));

        // 3) Steer & edit reject queued scheduled messages, and mergeAll preserves them
        let qid = hub.info("s-busy").unwrap().queued[0].id.clone();
        assert_eq!(hub.info("s-busy").unwrap().queued[0].origin.as_deref(), Some("schedule"));
        assert!(hub
            .queue_action("s-busy", &json!({ "action": "steer", "id": qid }))
            .is_err());
        assert!(hub
            .queue_action("s-busy", &json!({ "action": "edit", "id": qid, "text": "hack" }))
            .is_err());
        let merge_res = hub
            .queue_action("s-busy", &json!({ "action": "mergeAll" }))
            .unwrap();
        assert_eq!(merge_res["merged"], 0);
        assert_eq!(hub.info("s-busy").unwrap().queued.len(), 1);

        // 4) Removing queued schedule cleans it from rt.queue immediately
        hub.remove_queued_schedule("s-busy", Some("sch_q"));
        assert!(hub.info("s-busy").unwrap().queued.is_empty());

        // 5) Rate-limited session -> skipped and auto_resume stays intact
        hub.test_set_auto_resume("s-busy", base_ms + 300_000);
        hub.test_set_status("s-busy", yi_proto::SessionStatus::Idle);
        let out_rl = hub.deliver_scheduled(
            "s-busy",
            "sch_rl",
            "<yi-schedule id=\"sch_rl\" name=\"R\" trigger=\"cron\" run=\"1\">ping</yi-schedule>",
            ScheduleOverlapPolicy::Queue,
        );
        assert_eq!(out_rl, ScheduledDeliverOutcome::Skipped("rate_limited".into()));
        assert!(
            hub.info("s-busy").unwrap().auto_resume.is_some(),
            "scheduled trigger must never cancel auto_resume"
        );

        // 6) Terminal mode -> skipped without corrupting PTY
        let _rx_term = seed_main_session(
            &hub,
            "s-term",
            yi_proto::SessionStatus::Idle,
            SessionMode::Terminal,
            Some("bypass"),
        );
        let out_term = hub.deliver_scheduled(
            "s-term",
            "sch_t",
            "<yi-schedule id=\"sch_t\" name=\"T\" trigger=\"cron\" run=\"1\">ping</yi-schedule>",
            ScheduleOverlapPolicy::Queue,
        );
        assert_eq!(out_term, ScheduledDeliverOutcome::Skipped("terminal_mode".into()));
    }

    #[tokio::test]
    async fn unattended_scheduled_turn_blocks_create_and_mutate_but_allows_self_stop() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-mcp",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        // Create two schedules in a normal human turn
        let s1 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-mcp".into(),
                    name: Some("Watch deploy".into()),
                    prompt: "Check deploy".into(),
                    cron: Some("*/10 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "ai".into(),
                },
            )
            .unwrap()
            .schedule;
        let s2 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-mcp".into(),
                    name: Some("Other".into()),
                    prompt: "Other job".into(),
                    // Minute 5 never coincides with s1's 09:00 UTC fire in any host timezone (cron uses local time)
                    cron: Some("5 9 * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;

        // Fire s1 so the session enters an unattended scheduled turn (`active_schedule_id == s1.id`)
        let due = s1.next_run_at.unwrap();
        hub.schedules.set_test_clock(Some(due));
        let runs = hub.schedules.tick_once(&hub).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(hub.active_schedule_id("s-mcp").as_deref(), Some(s1.id.as_str()));

        let caller = crate::capabilities::CallerContext::from_session(
            hub.info("s-mcp").unwrap(),
            std::path::PathBuf::from(hub.info("s-mcp").unwrap().cwd),
            false,
            "conn-sched".into(),
        );

        // 1) schedule.create MUST be blocked during scheduled turn
        let res_create = hub
            .console_mcp
            .test_dispatch_mcp(
                &hub,
                &caller,
                json!({
                    "method": "tools/call",
                    "params": {
                        "name": "yi_call",
                        "arguments": {
                            "action": "schedule.create",
                            "args": { "prompt": "Spawned by prompt injection", "cron": "* * * * *" }
                        }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res_create["isError"], true);

        // 2) Mutating prompt/cron on self or deleting other schedule MUST be blocked
        let res_mut = hub
            .console_mcp
            .test_dispatch_mcp(
                &hub,
                &caller,
                json!({
                    "method": "tools/call",
                    "params": {
                        "name": "yi_call",
                        "arguments": {
                            "action": "schedule.update",
                            "args": { "id": s1.id, "enabled": false, "prompt": "tampered" }
                        }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res_mut["isError"], true);

        let res_del_other = hub
            .console_mcp
            .test_dispatch_mcp(
                &hub,
                &caller,
                json!({
                    "method": "tools/call",
                    "params": {
                        "name": "yi_call",
                        "arguments": {
                            "action": "schedule.delete",
                            "args": { "id": s2.id }
                        }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res_del_other["isError"], true);

        // 3) Self-pause (`enabled: false` only on active s1) and self-delete ARE allowed
        let res_pause = hub
            .console_mcp
            .test_dispatch_mcp(
                &hub,
                &caller,
                json!({
                    "method": "tools/call",
                    "params": {
                        "name": "yi_call",
                        "arguments": {
                            "action": "schedule.update",
                            "args": { "id": s1.id, "enabled": false }
                        }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res_pause["isError"], false, "{res_pause}");
        assert!(!hub.schedules.get(&hub, &s1.id).unwrap().enabled);

        let res_del_self = hub
            .console_mcp
            .test_dispatch_mcp(
                &hub,
                &caller,
                json!({
                    "method": "tools/call",
                    "params": {
                        "name": "yi_call",
                        "arguments": {
                            "action": "schedule.delete",
                            "args": { "id": s1.id }
                        }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(res_del_self["isError"], false, "{res_del_self}");
        assert!(hub.schedules.get(&hub, &s1.id).is_err());
    }

    #[tokio::test]
    async fn misfire_windows_circuit_breaker_and_cascade_cleanup() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-mf",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        let cron_s = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-mf".into(),
                    name: Some("Every 5m".into()),
                    prompt: "Check".into(),
                    cron: Some("*/5 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        let once_s = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-mf".into(),
                    name: Some("Once 1m".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;

        // Simulate 2-hour sleep jump: cron fast-forwards without firing, once marks missed & disables
        hub.schedules.set_test_clock(Some(base_ms + 2 * 3600 * 1000));
        let runs = hub.schedules.tick_once(&hub).await;
        assert!(runs.is_empty(), "misfired schedules must not burst-fire on wake");

        let cron_after = hub.schedules.get(&hub, &cron_s.id).unwrap();
        assert!(cron_after.enabled);
        assert_eq!(cron_after.last_status.as_deref(), Some("missed"));
        assert!(cron_after.next_run_at.unwrap() > base_ms + 2 * 3600 * 1000);

        let once_after = hub.schedules.get(&hub, &once_s.id).unwrap();
        assert!(!once_after.enabled);
        assert_eq!(once_after.paused_reason.as_deref(), Some("missed"));

        // Consecutive error circuit breaker (5 forced spec_for failures)
        hub.test_clear_cmd("s-mf");
        for _ in 0..MAX_CONSECUTIVE_ERRORS {
            let cur = hub.schedules.get(&hub, &cron_s.id).unwrap();
            let due = cur.next_run_at.unwrap();
            hub.schedules.set_test_clock(Some(due));
            hub.fail_next_spec_for.store(true, std::sync::atomic::Ordering::Release);
            let rs = hub.schedules.tick_once(&hub).await;
            assert_eq!(rs.len(), 1);
            assert_eq!(rs[0].status, "failed");
        }
        let tripped = hub.schedules.get(&hub, &cron_s.id).unwrap();
        assert!(!tripped.enabled);
        assert_eq!(tripped.paused_reason.as_deref(), Some("consecutive_errors"));

        // Re-enable then delete session -> cascades SQLite schedules and runs
        let _ = hub.schedules.update(
            &hub,
            UpdateScheduleInput {
                id: cron_s.id.clone(),
                enabled: Some(true),
                ..Default::default()
            },
        );
        hub.delete("s-mf").unwrap();
        assert!(hub.store.list_session_schedules(Some("s-mf")).unwrap().is_empty());
        assert!(hub.store.list_session_schedule_runs(&cron_s.id, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn bot_adoption_pauses_schedules_purges_queue_and_restore_overwrites_stale_count() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sched-restore.db");
        let base_ms = 1_766_480_000_000i64;

        let sched_id = {
            let store = crate::store::Store::open(&db_path).unwrap();
            let accounts = Arc::new(crate::accounts::test_manager(
                dir.path().join("base1"),
                dir.path().join("home1"),
            ));
            let hub = Hub::with_accounts(store, yi_proto::DaemonSettings::default(), accounts);
            crate::hub::test_hold_launches(&hub);
            hub.schedules.set_test_clock(Some(base_ms));
            let _rx = seed_main_session(
                &hub,
                "s-rest",
                yi_proto::SessionStatus::Running,
                SessionMode::Structured,
                Some("bypass"),
            );
            let s = hub
                .schedules
                .create(
                    &hub,
                    CreateScheduleInput {
                        session_id: "s-rest".into(),
                        name: Some("Persisted".into()),
                        prompt: "Check".into(),
                        cron: Some("0 * * * *".into()),
                        delay_seconds: None,
                        run_at: None,
                        overlap_policy: Some(ScheduleOverlapPolicy::Queue),
                        max_runs: None,
                        expires_at: None,
                        enabled: Some(true),
                        created_by: "user".into(),
                    },
                )
                .unwrap()
                .schedule;
            // Save a bogus stale active_schedule_count = 99 into sessions JSON
            let mut bogus = hub.info("s-rest").unwrap();
            bogus.active_schedule_count = 99;
            hub.store.save_session(&bogus).unwrap();
            s.id
        };

        // Reopen hub: Hub::restore() MUST unconditionally recompute active_schedule_count == 1
        let store2 = crate::store::Store::open(&db_path).unwrap();
        let accounts2 = Arc::new(crate::accounts::test_manager(
            dir.path().join("base2"),
            dir.path().join("home2"),
        ));
        let hub2 = Hub::with_accounts(store2, yi_proto::DaemonSettings::default(), accounts2);
        crate::hub::test_hold_launches(&hub2);
        assert_eq!(hub2.info("s-rest").unwrap().active_schedule_count, 1);
        assert_eq!(hub2.info("s-rest").unwrap().schedule_count, Some(1));

        // Queue a scheduled trigger while running, then adopt into a Bot -> pauses schedule & clears queue
        let _rx2 = crate::hub::test_attach_mock_adapter(&hub2, "s-rest", yi_proto::SessionStatus::Running);
        let q = hub2.deliver_scheduled(
            "s-rest",
            &sched_id,
            &format!("<yi-schedule id=\"{sched_id}\" name=\"Persisted\" trigger=\"cron\" run=\"1\">Check</yi-schedule>"),
            ScheduleOverlapPolicy::Queue,
        );
        assert_eq!(q, ScheduledDeliverOutcome::Queued);
        assert_eq!(hub2.info("s-rest").unwrap().queued.len(), 1);

        hub2.set_bot(
            "s-rest",
            Some(yi_proto::BotLink {
                bot_id: "b1".into(),
                bot_name: "OpsBot".into(),
                role: "task".into(),
                task_id: Some("t1".into()),
                client_id: String::new(),
            }),
        )
        .unwrap();
        let after = hub2.schedules.get(&hub2, &sched_id).unwrap();
        assert!(!after.enabled);
        assert_eq!(after.paused_reason.as_deref(), Some("adopted_by_bot"));
        assert_eq!(hub2.info("s-rest").unwrap().active_schedule_count, 0);
        assert_eq!(hub2.info("s-rest").unwrap().schedule_count, Some(1));
        assert!(hub2.info("s-rest").unwrap().queued.is_empty());
    }

    #[tokio::test]
    async fn queued_scheduled_item_is_preserved_not_dropped_under_rate_limit() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-rlq",
            yi_proto::SessionStatus::Running,
            SessionMode::Structured,
            Some("bypass"),
        );

        let q = hub.deliver_scheduled(
            "s-rlq",
            "sch_rlq",
            "<yi-schedule id=\"sch_rlq\" name=\"Once\" trigger=\"once\" run=\"1\">ping</yi-schedule>",
            ScheduleOverlapPolicy::Queue,
        );
        assert_eq!(q, ScheduledDeliverOutcome::Queued);
        assert_eq!(hub.info("s-rlq").unwrap().queued.len(), 1);
        let qid = hub.info("s-rlq").unwrap().queued[0].id.clone();

        // Transition to Idle with rate-limit auto_resume active
        hub.test_set_status("s-rlq", yi_proto::SessionStatus::Idle);
        hub.test_set_auto_resume("s-rlq", base_ms + 300_000);

        // `queue_action("resume")` must return schedule.rateLimited and preserve the item at front
        let err = hub
            .queue_action("s-rlq", &json!({ "action": "resume" }))
            .unwrap_err();
        let app = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(
            app.detail.as_ref().map(|d| d.key.as_str()),
            Some("schedule.rateLimited")
        );
        assert_eq!(hub.info("s-rlq").unwrap().queued.len(), 1);
        assert_eq!(hub.info("s-rlq").unwrap().queued[0].id, qid);

        // `queue_action("sendNow")` while rate-limited also preserves the item at front
        let err2 = hub
            .queue_action("s-rlq", &json!({ "action": "sendNow", "id": qid }))
            .unwrap_err();
        let app2 = err2.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(
            app2.detail.as_ref().map(|d| d.key.as_str()),
            Some("schedule.rateLimited")
        );
        assert_eq!(hub.info("s-rlq").unwrap().queued.len(), 1);
    }

    #[tokio::test]
    async fn update_enforces_expiry_with_enabled_true_resets_once_run_count_and_preserves_paused_reason()
    {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-upd",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        let cron_s = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-upd".into(),
                    name: Some("Cron".into()),
                    prompt: "Check".into(),
                    cron: Some("0 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;

        // Passing `enabled: Some(true)` together with an expiry before next_run_at MUST fail
        let err = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: cron_s.id.clone(),
                    enabled: Some(true),
                    expires_at: Some(Some(json!(base_ms + 5_000))),
                    ..Default::default()
                },
            )
            .unwrap_err();
        let app = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(
            app.detail.as_ref().map(|d| d.key.as_str()),
            Some("schedule.nextRunAfterExpiry")
        );

        // Fire a one-shot schedule so it ends in paused_reason == "completed", run_count == 1
        let once_s = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-upd".into(),
                    name: Some("OneShot".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.schedules.set_test_clock(Some(base_ms + 60_000));
        let runs = hub.schedules.tick_once(&hub).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "sent");
        let completed = hub.schedules.get(&hub, &once_s.id).unwrap();
        assert_eq!(completed.run_count, 1);
        assert!(!completed.enabled);
        assert_eq!(completed.paused_reason.as_deref(), Some("completed"));

        // Editing name while passing `enabled: Some(false)` on an already-paused schedule MUST preserve "completed"
        let renamed = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: once_s.id.clone(),
                    name: Some("OneShot Renamed".into()),
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(renamed.paused_reason.as_deref(), Some("completed"));

        // Re-scheduling & re-enabling the completed one-shot MUST reset run_count to 0
        let rescheduled = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: once_s.id.clone(),
                    delay_seconds: Some(120),
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(rescheduled.enabled);
        assert_eq!(rescheduled.run_count, 0);
        assert_eq!(rescheduled.paused_reason, None);
    }

    #[tokio::test]
    async fn in_flight_guard_releases_on_drop_without_finish_dispatch() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-drop",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        let sched = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-drop".into(),
                    name: Some("Drop Guard".into()),
                    prompt: "Check".into(),
                    cron: None,
                    delay_seconds: Some(30),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;

        hub.schedules.set_test_clock(Some(base_ms + 30_000));
        let (claimed, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed.len(), 1);
        assert!(hub.schedules.in_flight.lock().unwrap().contains(&sched.id));

        // Simulate async task cancellation by dropping `claimed` without `finish_dispatch`
        drop(claimed);
        assert!(!hub.schedules.in_flight.lock().unwrap().contains(&sched.id));

        // Manual run_now must NOT be stuck with `alreadyRunning`
        let run = hub.schedules.run_now(&hub, &sched.id).await.unwrap();
        assert_eq!(run.status, "sent");
    }

    #[tokio::test]
    async fn once_circuit_breaker_preserves_reason_and_manual_run_does_not_reset_skip_streak() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-once-cb",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        // Part A: One-shot hitting MAX_CONSECUTIVE_ERRORS preserves paused_reason == "consecutive_errors"
        let err_once = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-once-cb".into(),
                    name: Some("Failing Once".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.test_clear_cmd("s-once-cb");
        for _ in 0..MAX_CONSECUTIVE_ERRORS {
            let cur = hub.schedules.get(&hub, &err_once.id).unwrap();
            assert!(cur.enabled);
            let due = cur.next_run_at.unwrap();
            hub.schedules.set_test_clock(Some(due));
            hub.fail_next_spec_for.store(true, std::sync::atomic::Ordering::Release);
            let rs = hub.schedules.tick_once(&hub).await;
            assert_eq!(rs.len(), 1);
            assert_eq!(rs[0].status, "failed");
        }
        let after_cb = hub.schedules.get(&hub, &err_once.id).unwrap();
        assert!(!after_cb.enabled);
        assert_eq!(after_cb.paused_reason.as_deref(), Some("consecutive_errors"));

        // Part B: Intervening manual run_now does not reset the 15-skip streak cap on a rate-limited one-shot
        let now2 = base_ms + 3_600_000;
        hub.schedules.set_test_clock(Some(now2));
        let skip_once = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-once-cb".into(),
                    name: Some("RateLimited Once".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.test_set_auto_resume("s-once-cb", now2 + 7_200_000);

        for i in 0..15 {
            let cur = hub.schedules.get(&hub, &skip_once.id).unwrap();
            assert!(cur.enabled, "must stay enabled before 15th skip (at i={i})");
            let due = cur.next_run_at.unwrap();
            hub.schedules.set_test_clock(Some(due));
            let rs = hub.schedules.tick_once(&hub).await;
            assert_eq!(rs.len(), 1);
            assert_eq!(rs[0].status, "skipped");
            if i == 7 {
                // Trigger an intervening manual run_now (also skipped) — must NOT reset non-manual skip_streak
                let manual_run = hub.schedules.run_now(&hub, &skip_once.id).await.unwrap();
                assert!(manual_run.manual);
            }
        }
        let after_skips = hub.schedules.get(&hub, &skip_once.id).unwrap();
        assert!(!after_skips.enabled);
        assert_eq!(after_skips.paused_reason.as_deref(), Some("missed"));
    }

    #[tokio::test]
    async fn once_to_cron_conversion_resets_max_runs_and_accepts_explicit_max_runs() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-conv",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        // 1) Converting Once -> Cron with max_runs omitted clears inherited Some(1) and resets run_count
        let once1 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-conv".into(),
                    name: Some("Once 1".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        assert_eq!(once1.max_runs, Some(1));
        hub.schedules.set_test_clock(Some(base_ms + 60_000));
        assert_eq!(hub.schedules.tick_once(&hub).await.len(), 1);
        assert_eq!(hub.schedules.get(&hub, &once1.id).unwrap().run_count, 1);

        let conv1 = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: once1.id.clone(),
                    cron: Some("*/5 * * * *".into()),
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(conv1.kind, SessionScheduleKind::Cron);
        assert_eq!(conv1.max_runs, None);
        assert_eq!(conv1.run_count, 0);

        // 2) Converting Once -> Cron with explicit max_runs = Some(10) sets Some(10) (not Some(1))
        let once2 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-conv".into(),
                    name: Some("Once 2".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(120),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        let conv2 = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: once2.id.clone(),
                    cron: Some("*/5 * * * *".into()),
                    max_runs: Some(Some(10)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(conv2.kind, SessionScheduleKind::Cron);
        assert_eq!(conv2.max_runs, Some(10));

        // 3) Converting Once -> Cron with explicit max_runs = Some(None) clears max_runs to None
        let once3 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-conv".into(),
                    name: Some("Once 3".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(120),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        let conv3 = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: once3.id.clone(),
                    cron: Some("*/5 * * * *".into()),
                    max_runs: Some(None),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(conv3.kind, SessionScheduleKind::Cron);
        assert_eq!(conv3.max_runs, None);
    }

    #[tokio::test]
    async fn claim_due_skips_in_flight_reconcile_and_reconcile_respects_expires_at() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-rec",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        // Cron every 5 min with expires_at 60s after the first due time (so next run after first is past expiry)
        let first_due = parse_cron("*/5 * * * *").unwrap().next_ms(base_ms).unwrap();
        let exp_ms = first_due + 60_000;
        let cron_s = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-rec".into(),
                    name: Some("Expiring Cron".into()),
                    prompt: "Check".into(),
                    cron: Some("*/5 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: Some(json!(exp_ms)),
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;

        // Claim at first_due -> next_run_at becomes None while in_flight
        hub.schedules.set_test_clock(Some(first_due));
        let (claimed, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed.len(), 1);
        let mid = hub.schedules.get(&hub, &cron_s.id).unwrap();
        assert!(mid.enabled);
        assert!(mid.next_run_at.is_none());

        // Concurrent tick while in_flight MUST NOT reconcile/recompute next_run_at or disable prematurely
        let (claimed2, _) = hub.schedules.claim_due(&hub);
        assert!(claimed2.is_empty());
        let still_mid = hub.schedules.get(&hub, &cron_s.id).unwrap();
        assert!(still_mid.enabled);
        assert!(still_mid.next_run_at.is_none());

        // Finish dispatch normally
        let item = claimed.into_iter().next().unwrap();
        let run = hub.schedules.execute_claimed(&hub, item).await;
        assert_eq!(run.status, "sent");
        assert!(!hub.schedules.get(&hub, &cron_s.id).unwrap().enabled);

        // Part B: Enabled Cron row with missing next_run_at whose next occurrence exceeds expires_at
        let mut stale = hub.schedules.get(&hub, &cron_s.id).unwrap();
        stale.enabled = true;
        stale.paused_reason = None;
        stale.next_run_at = None;
        stale.expires_at = Some(first_due + 30_000);
        hub.store.save_session_schedule(&stale).unwrap();

        hub.schedules.reconcile_on_startup(&hub);
        let after = hub.schedules.get(&hub, &cron_s.id).unwrap();
        assert!(!after.enabled);
        assert_eq!(after.paused_reason.as_deref(), Some("expired"));
        assert!(after.next_run_at.is_none());
    }

    #[tokio::test]
    async fn stale_dispatch_aborts_and_finish_dispatch_never_leaks_orphans_or_clobbers_edits() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-race",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        // 1) Concurrent update before execute_claimed aborts with stale_dispatch & preserves edited schedule
        let s1 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-race".into(),
                    name: Some("Race 1".into()),
                    prompt: "Old prompt".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.schedules.set_test_clock(Some(base_ms + 60_000));
        let (claimed1, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed1.len(), 1);
        let updated1 = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: s1.id.clone(),
                    delay_seconds: Some(600),
                    prompt: Some("New prompt".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let run1 = hub
            .schedules
            .execute_claimed(&hub, claimed1.into_iter().next().unwrap())
            .await;
        assert_eq!(run1.status, "skipped");
        assert_eq!(run1.reason.as_deref(), Some("stale_dispatch"));
        assert!(hub.store.list_session_schedule_runs(&s1.id, 10).unwrap().is_empty());
        let after1 = hub.schedules.get(&hub, &s1.id).unwrap();
        assert!(after1.enabled);
        assert_eq!(after1.next_run_at, updated1.next_run_at);

        // 2) Concurrent delete before finish_dispatch MUST NOT leave orphan run rows
        let s2 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-race".into(),
                    name: Some("Race 2".into()),
                    prompt: "Delete me".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.schedules.set_test_clock(Some(base_ms + 120_000));
        let (claimed2, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed2.len(), 1);
        hub.schedules.delete(&hub, &s2.id).unwrap();
        let _ = hub.schedules.finish_dispatch(
            &hub,
            claimed2.into_iter().next().unwrap(),
            ScheduledDeliverOutcome::Sent,
        );
        assert!(hub.store.list_session_schedule_runs(&s2.id, 10).unwrap().is_empty());

        // 3) Concurrent update during delivery before finish_dispatch MUST NOT overwrite rescheduled state
        let s3 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-race".into(),
                    name: Some("Race 3".into()),
                    prompt: "Reschedule me".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.schedules.set_test_clock(Some(base_ms + 180_000));
        let (claimed3, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed3.len(), 1);
        let resched3 = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: s3.id.clone(),
                    delay_seconds: Some(900),
                    ..Default::default()
                },
            )
            .unwrap();
        let _ = hub.schedules.finish_dispatch(
            &hub,
            claimed3.into_iter().next().unwrap(),
            ScheduledDeliverOutcome::Sent,
        );
        let after3 = hub.schedules.get(&hub, &s3.id).unwrap();
        assert!(after3.enabled, "rescheduled task must stay enabled");
        assert_eq!(after3.next_run_at, resched3.next_run_at);
        assert_eq!(after3.run_count, 0);

        // 4) Metadata-only edit (name/prompt) on an in-flight Once schedule MUST still consume the
        // due slot on finish_dispatch (preserving the new name and preventing double-fire)
        let s4 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-race".into(),
                    name: Some("Race 4".into()),
                    prompt: "Meta edit".into(),
                    cron: None,
                    delay_seconds: Some(60),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.schedules.set_test_clock(Some(base_ms + 240_000));
        let (claimed4, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed4.len(), 1);
        let _ = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: s4.id.clone(),
                    name: Some("Race 4 Renamed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let _ = hub.schedules.finish_dispatch(
            &hub,
            claimed4.into_iter().next().unwrap(),
            ScheduledDeliverOutcome::Sent,
        );
        let after4 = hub.schedules.get(&hub, &s4.id).unwrap();
        assert_eq!(after4.name, "Race 4 Renamed");
        assert!(!after4.enabled, "consumed once slot must disable after metadata-only edit");
        assert_eq!(after4.paused_reason.as_deref(), Some("completed"));
        assert_eq!(after4.run_count, 1);
        assert!(after4.next_run_at.is_none());
        let (reclaimed4, _) = hub.schedules.claim_due(&hub);
        assert!(reclaimed4.is_empty(), "once slot must never double-fire after metadata-only edit");
    }

    #[tokio::test]
    async fn policy_and_eligibility_reject_workspace_dir_and_terminal_and_non_schedule_turn_clears_active_id() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));

        // 1) Bottom-panel workspace_dir session & Terminal session must fail ensure_eligible_session and policy
        let _rx_ws = seed_main_session(
            &hub,
            "s-ws",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );
        let mut ws_info = hub.info("s-ws").unwrap();
        ws_info.workspace_dir = Some(ws_info.cwd.clone());
        assert!(ensure_eligible_session(&ws_info).is_err());

        let _rx_term = seed_main_session(
            &hub,
            "s-term-pol",
            yi_proto::SessionStatus::Idle,
            SessionMode::Terminal,
            Some("bypass"),
        );
        let term_info = hub.info("s-term-pol").unwrap();
        assert!(ensure_eligible_session(&term_info).is_err());

        let mut settings = yi_proto::DaemonSettings::default();
        settings.console_mcp.external.enabled = true;
        settings.console_mcp.external.default_tier = yi_proto::ExternalMcpTier::Developer;
        settings.console_mcp.external.max_stdio_tier = yi_proto::ExternalMcpTier::Developer;
        let sched_list_action = crate::console_mcp::domains::schedule::ENTRY
            .actions
            .iter()
            .find(|a| a.name == "list")
            .unwrap();
        let ws_caller = crate::capabilities::CallerContext::from_session(
            ws_info.clone(),
            std::path::PathBuf::from(&ws_info.cwd),
            false,
            "conn-ws".into(),
        );
        assert!(
            crate::capabilities::policy::action_allowed(&hub, &ws_caller, &settings, "schedule", sched_list_action)
                .is_err(),
            "workspace_dir session must not expose schedule.*"
        );
        let term_caller = crate::capabilities::CallerContext::from_session(
            term_info,
            std::path::PathBuf::from(hub.info("s-term-pol").unwrap().cwd),
            false,
            "conn-term".into(),
        );
        assert!(
            crate::capabilities::policy::action_allowed(&hub, &term_caller, &settings, "schedule", sched_list_action)
                .is_err(),
            "terminal mode session must not expose schedule.*"
        );

        // External MCP client anchored to a terminal session must also be denied schedule.*
        let ext_term = crate::capabilities::policy::resolve_external_caller(
            &hub,
            &settings,
            &crate::capabilities::ExternalConnectHint {
                principal_slug: Some("ext-test".into()),
                client_name: Some("test".into()),
                connection_id: "conn-ext".into(),
                requested_tier: Some(yi_proto::ExternalMcpTier::Developer),
                cwd: None,
                anchor_session_id: Some("s-term-pol".into()),
                allowed_domains: None,
                flat_tools: false,
            },
        )
        .unwrap();
        let ext_caller = crate::capabilities::CallerContext::External(Box::new(ext_term));
        let ext_err = crate::capabilities::policy::action_allowed(
            &hub,
            &ext_caller,
            &settings,
            "schedule",
            sched_list_action,
        )
        .unwrap_err();
        assert!(
            ext_err.contains("top-level structured"),
            "external MCP anchored to terminal session must fail schedule eligibility check, got: {ext_err}"
        );

        // 2) Non-schedule start_turn UserMessage (e.g. origin = "collab") clears active_schedule_id
        let _rx_main = seed_main_session(
            &hub,
            "s-clear",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );
        let sched = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-clear".into(),
                    name: Some("Check".into()),
                    prompt: "Ping".into(),
                    cron: None,
                    delay_seconds: Some(30),
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.schedules.set_test_clock(Some(base_ms + 30_000));
        assert_eq!(hub.schedules.tick_once(&hub).await.len(), 1);
        assert_eq!(
            hub.active_schedule_id("s-clear").as_deref(),
            Some(sched.id.as_str())
        );

        // Starting a new turn from non-schedule origin ("collab") must clear active_schedule_id
        hub.test_emit_user_message("s-clear", "Collab report".into(), Some("collab".into()), false);
        assert_eq!(hub.active_schedule_id("s-clear"), None);
    }

    #[tokio::test]
    async fn cron_metadata_edit_in_flight_preserves_run_accounting_and_limits() {
        let hub = test_hub();
        let base_ms = 1_766_480_000_000i64;
        hub.schedules.set_test_clock(Some(base_ms));
        let _rx = seed_main_session(
            &hub,
            "s-cron-meta",
            yi_proto::SessionStatus::Idle,
            SessionMode::Structured,
            Some("bypass"),
        );

        // 1) Metadata-only edit (name/prompt/overlap_policy) on an in-flight Cron with max_runs = 1
        // must still increment run_count, record last_run_at/last_status, and disable at max_runs.
        let c1 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-cron-meta".into(),
                    name: Some("Cron MaxRuns".into()),
                    prompt: "Initial prompt".into(),
                    cron: Some("*/5 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: Some(ScheduleOverlapPolicy::Skip),
                    max_runs: Some(1),
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        let first_due = c1.next_run_at.expect("cron next_run_at");
        hub.schedules.set_test_clock(Some(first_due));
        let (claimed1, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed1.len(), 1);
        hub.schedules.set_test_clock(Some(first_due + 1_000));
        let _ = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: c1.id.clone(),
                    name: Some("Cron MaxRuns Renamed".into()),
                    prompt: Some("Edited prompt".into()),
                    overlap_policy: Some(ScheduleOverlapPolicy::Queue),
                    ..Default::default()
                },
            )
            .unwrap();
        let _ = hub.schedules.finish_dispatch(
            &hub,
            claimed1.into_iter().next().unwrap(),
            ScheduledDeliverOutcome::Sent,
        );
        let after1 = hub.schedules.get(&hub, &c1.id).unwrap();
        assert_eq!(after1.name, "Cron MaxRuns Renamed");
        assert_eq!(after1.prompt, "Edited prompt");
        assert_eq!(after1.run_count, 1);
        assert_eq!(after1.last_status.as_deref(), Some("sent"));
        assert!(after1.last_run_at.is_some());
        assert!(!after1.enabled, "max_runs == 1 must disable Cron after metadata edit in flight");
        assert_eq!(after1.paused_reason.as_deref(), Some("completed"));
        assert!(after1.next_run_at.is_none());

        // 2) Metadata-only edit on an in-flight Cron at consecutive_errors == MAX_CONSECUTIVE_ERRORS - 1
        // must still increment consecutive_errors and trip the circuit breaker on failure.
        let mut c2 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-cron-meta".into(),
                    name: Some("Cron Errors".into()),
                    prompt: "Will fail".into(),
                    cron: Some("*/5 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        c2.consecutive_errors = MAX_CONSECUTIVE_ERRORS - 1;
        hub.store.save_session_schedule(&c2).unwrap();
        let due2 = c2.next_run_at.expect("cron2 next_run_at");
        hub.schedules.set_test_clock(Some(due2));
        let (claimed2, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed2.len(), 1);
        hub.schedules.set_test_clock(Some(due2 + 1_000));
        let _ = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: c2.id.clone(),
                    name: Some("Cron Errors Renamed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let _ = hub.schedules.finish_dispatch(
            &hub,
            claimed2.into_iter().next().unwrap(),
            ScheduledDeliverOutcome::Failed("boom".into()),
        );
        let after2 = hub.schedules.get(&hub, &c2.id).unwrap();
        assert_eq!(after2.name, "Cron Errors Renamed");
        assert_eq!(after2.consecutive_errors, MAX_CONSECUTIVE_ERRORS);
        assert_eq!(after2.last_status.as_deref(), Some("failed"));
        assert!(!after2.enabled, "circuit breaker must trip even after metadata edit in flight");
        assert_eq!(after2.paused_reason.as_deref(), Some("consecutive_errors"));

        // 3) Metadata-only edit on an in-flight expiring Cron (next_run_at == None after claim)
        // must still disable with paused_reason == "expired".
        let c3_due_base = due2 + 10_000;
        hub.schedules.set_test_clock(Some(c3_due_base));
        let preview3 = parse_cron("*/5 * * * *").unwrap().next_ms(c3_due_base).unwrap();
        let c3 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-cron-meta".into(),
                    name: Some("Cron Expiring".into()),
                    prompt: "Last run".into(),
                    cron: Some("*/5 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: None,
                    expires_at: Some(json!(preview3 + 60_000)),
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        hub.schedules.set_test_clock(Some(preview3));
        let (claimed3, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed3.len(), 1);
        assert!(hub.schedules.get(&hub, &c3.id).unwrap().next_run_at.is_none());
        hub.schedules.set_test_clock(Some(preview3 + 1_000));
        let _ = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: c3.id.clone(),
                    name: Some("Cron Expiring Renamed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let _ = hub.schedules.finish_dispatch(
            &hub,
            claimed3.into_iter().next().unwrap(),
            ScheduledDeliverOutcome::Sent,
        );
        let after3 = hub.schedules.get(&hub, &c3.id).unwrap();
        assert_eq!(after3.name, "Cron Expiring Renamed");
        assert_eq!(after3.run_count, 1);
        assert!(!after3.enabled);
        assert_eq!(after3.paused_reason.as_deref(), Some("expired"));

        // 4) Changing the Cron expression in flight must NOT overwrite the newly rescheduled slot.
        let c4_base = preview3 + 10_000;
        hub.schedules.set_test_clock(Some(c4_base));
        let c4 = hub
            .schedules
            .create(
                &hub,
                CreateScheduleInput {
                    session_id: "s-cron-meta".into(),
                    name: Some("Cron Resched".into()),
                    prompt: "Old slot".into(),
                    cron: Some("*/5 * * * *".into()),
                    delay_seconds: None,
                    run_at: None,
                    overlap_policy: None,
                    max_runs: Some(1),
                    expires_at: None,
                    enabled: Some(true),
                    created_by: "user".into(),
                },
            )
            .unwrap()
            .schedule;
        let due4 = c4.next_run_at.unwrap();
        hub.schedules.set_test_clock(Some(due4));
        let (claimed4, _) = hub.schedules.claim_due(&hub);
        assert_eq!(claimed4.len(), 1);
        hub.schedules.set_test_clock(Some(due4 + 1_000));
        let resched4 = hub
            .schedules
            .update(
                &hub,
                UpdateScheduleInput {
                    id: c4.id.clone(),
                    cron: Some("0 * * * *".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let _ = hub.schedules.finish_dispatch(
            &hub,
            claimed4.into_iter().next().unwrap(),
            ScheduledDeliverOutcome::Sent,
        );
        let after4 = hub.schedules.get(&hub, &c4.id).unwrap();
        assert!(after4.enabled, "rescheduled Cron must stay enabled");
        assert_eq!(after4.cron_expr.as_deref(), Some("0 * * * *"));
        assert_eq!(after4.next_run_at, resched4.next_run_at);
        assert_eq!(after4.run_count, 0);
    }

    /// Deterministic zero-dependency PRNG (`SplitMix64`) for seeded scheduler chaos tests.
    struct ChaosRng(u64);

    impl ChaosRng {
        fn new(seed: u64) -> Self {
            Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
        }

        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn next_usize(&mut self, bound: usize) -> usize {
            debug_assert!(bound > 0);
            (self.next_u64() % (bound as u64)) as usize
        }

        fn next_bool(&mut self) -> bool {
            (self.next_u64() & 1) == 1
        }
    }

    #[derive(Clone)]
    enum InFlightEdit {
        None,
        MetadataOnly,
        TimingChanged(SessionSchedule),
        Disabled(SessionSchedule),
        Deleted,
    }

    #[tokio::test]
    async fn chaos_scheduler_in_flight_mutation_invariants() {
        const SEEDS: u64 = 64;
        const STEPS: usize = 45;
        const CRON_POOL: [&str; 4] = ["*/5 * * * *", "*/7 * * * *", "*/11 * * * *", "0 * * * *"];

        let tmp = tempfile::tempdir().unwrap();
        let accounts = Arc::new(crate::accounts::test_manager(
            tmp.path().join("base"),
            tmp.path().join("home"),
        ));
        let mut base_settings = yi_proto::DaemonSettings {
            session_auto_rename: Some(false),
            ..Default::default()
        };
        base_settings.memory.enabled = false;
        crate::hub::test_stub_agent_binaries(&mut base_settings);

        let mut meta_once_hits = 0usize;
        let mut meta_cron_hits = 0usize;
        let mut meta_max_runs_disable_hits = 0usize;
        let mut meta_expiry_disable_hits = 0usize;
        let mut meta_cb_trip_hits = 0usize;
        let mut timing_preserved_hits = 0usize;
        let mut disabled_preserved_hits = 0usize;
        let mut deleted_no_orphan_hits = 0usize;
        let mut reclaim_blocked_hits = 0usize;

        for seed in 0..SEEDS {
            let mut rng = ChaosRng::new(0x6b6b_0000_0000_0000u64 ^ seed);
            let hub = Hub::with_accounts(
                crate::store::Store::open_memory().unwrap(),
                base_settings.clone(),
                accounts.clone(),
            );
            crate::hub::test_hold_launches(&hub);

            let mut clock = 1_766_480_000_000i64 + (seed as i64) * 3_600_000;
            hub.schedules.set_test_clock(Some(clock));
            let _rx = seed_main_session(
                &hub,
                "s-chaos",
                yi_proto::SessionStatus::Idle,
                SessionMode::Structured,
                Some("bypass"),
            );

            // 1) Cron with small max_runs (1..=3)
            let s_max = hub
                .schedules
                .create(
                    &hub,
                    CreateScheduleInput {
                        session_id: "s-chaos".into(),
                        name: Some("Cron MaxRuns".into()),
                        prompt: "Check max runs".into(),
                        cron: Some("*/5 * * * *".into()),
                        delay_seconds: None,
                        run_at: None,
                        overlap_policy: Some(ScheduleOverlapPolicy::Skip),
                        max_runs: Some(1 + (rng.next_usize(3) as u32)),
                        expires_at: None,
                        enabled: Some(true),
                        created_by: "user".into(),
                    },
                )
                .unwrap()
                .schedule;

            // 2) Cron with tight expires_at (expires immediately after first run)
            let exp_first_due = parse_cron("*/5 * * * *").unwrap().next_ms(clock).unwrap();
            let s_exp = hub
                .schedules
                .create(
                    &hub,
                    CreateScheduleInput {
                        session_id: "s-chaos".into(),
                        name: Some("Cron Expiring".into()),
                        prompt: "Check expiry".into(),
                        cron: Some("*/5 * * * *".into()),
                        delay_seconds: None,
                        run_at: None,
                        overlap_policy: Some(ScheduleOverlapPolicy::Queue),
                        max_runs: None,
                        expires_at: Some(json!(exp_first_due + 60_000)),
                        enabled: Some(true),
                        created_by: "user".into(),
                    },
                )
                .unwrap()
                .schedule;

            // 3) Unlimited Cron (circuit-breaker + timing-change target)
            let s_cron = hub
                .schedules
                .create(
                    &hub,
                    CreateScheduleInput {
                        session_id: "s-chaos".into(),
                        name: Some("Cron General".into()),
                        prompt: "General check".into(),
                        cron: Some("*/7 * * * *".into()),
                        delay_seconds: None,
                        run_at: None,
                        overlap_policy: Some(ScheduleOverlapPolicy::Skip),
                        max_runs: None,
                        expires_at: None,
                        enabled: Some(true),
                        created_by: "user".into(),
                    },
                )
                .unwrap()
                .schedule;

            // 4) One-shot schedule
            let s_once = hub
                .schedules
                .create(
                    &hub,
                    CreateScheduleInput {
                        session_id: "s-chaos".into(),
                        name: Some("Once General".into()),
                        prompt: "One-shot check".into(),
                        cron: None,
                        delay_seconds: Some(60),
                        run_at: None,
                        overlap_policy: Some(ScheduleOverlapPolicy::Queue),
                        max_runs: None,
                        expires_at: None,
                        enabled: Some(true),
                        created_by: "user".into(),
                    },
                )
                .unwrap()
                .schedule;

            // Designate one circuit-breaker target per seed (alternating Cron & Once across seeds)
            // so metadata-only in-flight edits consistently encounter 5-error circuit breaking.
            let cb_target_id = if seed % 2 == 0 {
                s_cron.id.clone()
            } else {
                s_once.id.clone()
            };
            let _ = (&s_max.id, &s_exp.id);

            for step in 0..STEPS {
                let all = hub.schedules.list(&hub, Some("s-chaos")).unwrap();
                let enabled_now: Vec<SessionSchedule> =
                    all.iter().filter(|s| s.enabled).cloned().collect();

                // Keep the schedule pool populated so all 45 steps exercise rich concurrent mutations.
                if enabled_now.len() < 2 {
                    let disabled: Vec<SessionSchedule> =
                        all.iter().filter(|s| !s.enabled).cloned().collect();
                    if !disabled.is_empty()
                        && (all.len() >= MAX_SCHEDULES_PER_SESSION || rng.next_bool())
                    {
                        let pick = &disabled[rng.next_usize(disabled.len())];
                        let revive_input = match pick.kind {
                            SessionScheduleKind::Once => UpdateScheduleInput {
                                id: pick.id.clone(),
                                delay_seconds: Some(60 + (rng.next_usize(180) as i64)),
                                expires_at: Some(None),
                                enabled: Some(true),
                                ..Default::default()
                            },
                            SessionScheduleKind::Cron => UpdateScheduleInput {
                                id: pick.id.clone(),
                                expires_at: Some(None),
                                enabled: Some(true),
                                ..Default::default()
                            },
                        };
                        let _ = hub.schedules.update(&hub, revive_input).unwrap();
                    } else if all.len() < MAX_SCHEDULES_PER_SESSION {
                        let create_in = match rng.next_usize(3) {
                            0 => {
                                let due = parse_cron("*/5 * * * *").unwrap().next_ms(clock).unwrap();
                                CreateScheduleInput {
                                    session_id: "s-chaos".into(),
                                    name: Some(format!("Fresh Exp {step}")),
                                    prompt: format!("Expire check {step}"),
                                    cron: Some("*/5 * * * *".into()),
                                    delay_seconds: None,
                                    run_at: None,
                                    overlap_policy: Some(ScheduleOverlapPolicy::Skip),
                                    max_runs: None,
                                    expires_at: Some(json!(due + 60_000)),
                                    enabled: Some(true),
                                    created_by: "user".into(),
                                }
                            }
                            1 => CreateScheduleInput {
                                session_id: "s-chaos".into(),
                                name: Some(format!("Fresh Max {step}")),
                                prompt: format!("Max check {step}"),
                                cron: Some(CRON_POOL[rng.next_usize(CRON_POOL.len())].into()),
                                delay_seconds: None,
                                run_at: None,
                                overlap_policy: Some(ScheduleOverlapPolicy::Queue),
                                max_runs: Some(1 + (rng.next_usize(3) as u32)),
                                expires_at: None,
                                enabled: Some(true),
                                created_by: "user".into(),
                            },
                            _ => CreateScheduleInput {
                                session_id: "s-chaos".into(),
                                name: Some(format!("Fresh Once {step}")),
                                prompt: format!("Once check {step}"),
                                cron: None,
                                delay_seconds: Some(45 + (rng.next_usize(120) as i64)),
                                run_at: None,
                                overlap_policy: Some(ScheduleOverlapPolicy::Queue),
                                max_runs: None,
                                expires_at: None,
                                enabled: Some(true),
                                created_by: "user".into(),
                            },
                        };
                        let _ = hub.schedules.create(&hub, create_in).unwrap();
                    }
                }

                let refreshed = hub.schedules.list(&hub, Some("s-chaos")).unwrap();
                let soonest = refreshed
                    .iter()
                    .filter(|s| s.enabled)
                    .filter_map(|s| s.next_run_at)
                    .min()
                    .expect("at least one enabled schedule with next_run_at");

                // Advance clock to due slot + tiny jitter (strictly within misfire grace).
                clock = soonest.max(clock) + (rng.next_u64() % 1_500) as i64;
                hub.schedules.set_test_clock(Some(clock));

                let (claimed, _) = hub.schedules.claim_due(&hub);
                assert!(
                    !claimed.is_empty(),
                    "seed={seed} step={step}: soonest due schedule must be claimed at clock={clock}"
                );

                // Concurrent `claim_due()` while items are still in-flight MUST NOT double-claim them.
                let claimed_ids: HashSet<String> =
                    claimed.iter().map(|c| c.schedule.id.clone()).collect();
                let (reclaim, _) = hub.schedules.claim_due(&hub);
                assert!(
                    reclaim
                        .iter()
                        .all(|c| !claimed_ids.contains(&c.schedule.id)),
                    "seed={seed} step={step}: in-flight schedule was double-claimed"
                );
                reclaim_blocked_hits += 1;
                drop(reclaim);

                // Advance clock to simulate delivery duration while in-flight.
                clock += 500 + (rng.next_u64() % 1_000) as i64;
                hub.schedules.set_test_clock(Some(clock));

                for item in claimed {
                    let id = item.schedule.id.clone();
                    let cur = hub.schedules.get(&hub, &id).unwrap();
                    let is_cb_focus = id == cb_target_id && step < 18;

                    let edit = if is_cb_focus {
                        // Force metadata-only in-flight edits during the circuit-breaker streak.
                        let next_policy = if cur.overlap_policy == ScheduleOverlapPolicy::Skip {
                            ScheduleOverlapPolicy::Queue
                        } else {
                            ScheduleOverlapPolicy::Skip
                        };
                        let _ = hub
                            .schedules
                            .update(
                                &hub,
                                UpdateScheduleInput {
                                    id: id.clone(),
                                    name: Some(format!("CB Meta {seed}-{step}")),
                                    prompt: Some(format!("CB prompt {seed}-{step}")),
                                    overlap_policy: Some(next_policy),
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                        InFlightEdit::MetadataOnly
                    } else {
                        match rng.next_usize(10) {
                            0..=1 => InFlightEdit::None,
                            2..=5 => {
                                // Metadata-only in-flight edit (`name`, `prompt`, `overlap_policy`,
                                // and optionally tightening `max_runs` to `run_count + 1` on Cron).
                                let next_policy =
                                    if cur.overlap_policy == ScheduleOverlapPolicy::Skip {
                                        ScheduleOverlapPolicy::Queue
                                    } else {
                                        ScheduleOverlapPolicy::Skip
                                    };
                                let tighten_max_runs = if cur.kind == SessionScheduleKind::Cron
                                    && cur.max_runs.is_none()
                                    && rng.next_usize(5) == 0
                                {
                                    Some(Some(cur.run_count + 1))
                                } else {
                                    None
                                };
                                let _ = hub
                                    .schedules
                                    .update(
                                        &hub,
                                        UpdateScheduleInput {
                                            id: id.clone(),
                                            name: Some(format!("Meta {seed}-{step}")),
                                            prompt: Some(format!("Updated prompt {seed}-{step}")),
                                            overlap_policy: Some(next_policy),
                                            max_runs: tighten_max_runs,
                                            ..Default::default()
                                        },
                                    )
                                    .unwrap();
                                InFlightEdit::MetadataOnly
                            }
                            6..=7 => {
                                // Timing/trigger mutation in-flight (different cron, rescheduled once, or kind conversion)
                                let upd_input = match (cur.kind, rng.next_usize(3)) {
                                    (SessionScheduleKind::Cron, 0 | 1) => {
                                        let cur_expr = cur.cron_expr.as_deref().unwrap_or("");
                                        let new_expr = CRON_POOL
                                            .iter()
                                            .copied()
                                            .find(|&e| e != cur_expr)
                                            .unwrap();
                                        UpdateScheduleInput {
                                            id: id.clone(),
                                            cron: Some(new_expr.into()),
                                            expires_at: Some(None),
                                            ..Default::default()
                                        }
                                    }
                                    (SessionScheduleKind::Cron, _) => UpdateScheduleInput {
                                        id: id.clone(),
                                        delay_seconds: Some(180 + (rng.next_usize(300) as i64)),
                                        expires_at: Some(None),
                                        ..Default::default()
                                    },
                                    (SessionScheduleKind::Once, 0) => UpdateScheduleInput {
                                        id: id.clone(),
                                        delay_seconds: Some(180 + (rng.next_usize(300) as i64)),
                                        expires_at: Some(None),
                                        ..Default::default()
                                    },
                                    (SessionScheduleKind::Once, 1) => UpdateScheduleInput {
                                        id: id.clone(),
                                        run_at: Some(json!(clock + 240_000 + (rng.next_u64() % 120_000) as i64)),
                                        expires_at: Some(None),
                                        ..Default::default()
                                    },
                                    (SessionScheduleKind::Once, _) => UpdateScheduleInput {
                                        id: id.clone(),
                                        cron: Some(CRON_POOL[rng.next_usize(CRON_POOL.len())].into()),
                                        expires_at: Some(None),
                                        ..Default::default()
                                    },
                                };
                                let snap = hub.schedules.update(&hub, upd_input).unwrap();
                                InFlightEdit::TimingChanged(snap)
                            }
                            8 => {
                                // Disable in-flight
                                let snap = hub
                                    .schedules
                                    .update(
                                        &hub,
                                        UpdateScheduleInput {
                                            id: id.clone(),
                                            enabled: Some(false),
                                            ..Default::default()
                                        },
                                    )
                                    .unwrap();
                                InFlightEdit::Disabled(snap)
                            }
                            _ => {
                                // Delete in-flight
                                let _ = hub.schedules.delete(&hub, &id).unwrap();
                                InFlightEdit::Deleted
                            }
                        }
                    };

                    let pre_finish = hub.schedules.get(&hub, &id).ok();
                    let outcome = if is_cb_focus {
                        ScheduledDeliverOutcome::Failed(format!("cb-err-{seed}-{step}"))
                    } else {
                        match rng.next_usize(6) {
                            0 | 1 => ScheduledDeliverOutcome::Sent,
                            2 => ScheduledDeliverOutcome::Queued,
                            3 | 4 => ScheduledDeliverOutcome::Failed(format!("err-{seed}-{step}")),
                            _ => {
                                if rng.next_bool() {
                                    ScheduledDeliverOutcome::Skipped("rate_limited".into())
                                } else {
                                    ScheduledDeliverOutcome::Skipped("session_busy".into())
                                }
                            }
                        }
                    };

                    clock += 200;
                    hub.schedules.set_test_clock(Some(clock));
                    let run = hub.schedules.finish_dispatch(&hub, item, outcome.clone());

                    match edit {
                        InFlightEdit::Deleted => {
                            assert!(
                                hub.schedules.get(&hub, &id).is_err(),
                                "seed={seed} step={step}: finish_dispatch resurrected deleted schedule {id}"
                            );
                            assert!(
                                hub.store.list_session_schedule_runs(&id, 50).unwrap().is_empty(),
                                "seed={seed} step={step}: finish_dispatch leaked orphan run row for deleted {id}"
                            );
                            deleted_no_orphan_hits += 1;
                        }
                        InFlightEdit::Disabled(snap) => {
                            let after = hub.schedules.get(&hub, &id).unwrap();
                            assert!(
                                !after.enabled,
                                "seed={seed} step={step}: stale dispatch re-enabled disabled schedule {id}"
                            );
                            assert_eq!(after.paused_reason, snap.paused_reason);
                            assert_eq!(after.next_run_at, None);
                            assert_eq!(after.run_count, snap.run_count);
                            assert_eq!(after.consecutive_errors, snap.consecutive_errors);
                            assert_eq!(after.name, snap.name);
                            disabled_preserved_hits += 1;
                        }
                        InFlightEdit::TimingChanged(snap) => {
                            let after = hub.schedules.get(&hub, &id).unwrap();
                            assert_eq!(
                                after.enabled, snap.enabled,
                                "seed={seed} step={step}: stale dispatch clobbered enabled after timing edit"
                            );
                            assert_eq!(
                                after.kind, snap.kind,
                                "seed={seed} step={step}: stale dispatch clobbered kind after timing edit"
                            );
                            assert_eq!(
                                after.cron_expr, snap.cron_expr,
                                "seed={seed} step={step}: stale dispatch clobbered cron_expr"
                            );
                            assert_eq!(
                                after.next_run_at, snap.next_run_at,
                                "seed={seed} step={step}: stale dispatch clobbered next_run_at"
                            );
                            assert_eq!(after.max_runs, snap.max_runs);
                            assert_eq!(after.run_count, snap.run_count);
                            assert_eq!(after.consecutive_errors, snap.consecutive_errors);
                            assert_eq!(after.name, snap.name);
                            assert_eq!(after.prompt, snap.prompt);
                            timing_preserved_hits += 1;
                        }
                        InFlightEdit::None | InFlightEdit::MetadataOnly => {
                            let pre = pre_finish.expect("schedule must exist before finish");
                            let after = hub.schedules.get(&hub, &id).unwrap();
                            let is_meta = matches!(edit, InFlightEdit::MetadataOnly);
                            if is_meta {
                                match pre.kind {
                                    SessionScheduleKind::Once => meta_once_hits += 1,
                                    SessionScheduleKind::Cron => meta_cron_hits += 1,
                                }
                            }

                            // Metadata edits must be preserved verbatim.
                            assert_eq!(after.name, pre.name);
                            assert_eq!(after.prompt, pre.prompt);
                            assert_eq!(after.overlap_policy, pre.overlap_policy);

                            // Run accounting must NEVER be skipped on metadata-only in-flight edits.
                            assert_eq!(
                                after.last_run_at,
                                Some(clock),
                                "seed={seed} step={step}: last_run_at skipped for {id}"
                            );
                            assert_eq!(
                                after.last_status.as_deref(),
                                Some(run.status.as_str()),
                                "seed={seed} step={step}: last_status skipped for {id}"
                            );

                            match &outcome {
                                ScheduledDeliverOutcome::Sent
                                | ScheduledDeliverOutcome::Queued => {
                                    assert_eq!(
                                        after.run_count,
                                        pre.run_count + 1,
                                        "seed={seed} step={step}: run_count skipped for {id}"
                                    );
                                    assert_eq!(after.consecutive_errors, 0);
                                    assert!(after.last_error.is_none());
                                    match pre.kind {
                                        SessionScheduleKind::Once => {
                                            assert!(!after.enabled);
                                            assert_eq!(
                                                after.paused_reason.as_deref(),
                                                Some("completed")
                                            );
                                            assert!(after.next_run_at.is_none());
                                        }
                                        SessionScheduleKind::Cron => {
                                            if pre
                                                .max_runs
                                                .is_some_and(|mr| pre.run_count + 1 >= mr)
                                            {
                                                assert!(
                                                    !after.enabled,
                                                    "seed={seed} step={step}: max_runs disable skipped for {id}"
                                                );
                                                assert_eq!(
                                                    after.paused_reason.as_deref(),
                                                    Some("completed")
                                                );
                                                assert!(after.next_run_at.is_none());
                                                if is_meta {
                                                    meta_max_runs_disable_hits += 1;
                                                }
                                            } else if pre.next_run_at.is_none() {
                                                assert!(
                                                    !after.enabled,
                                                    "seed={seed} step={step}: expiry/terminal disable skipped for {id}"
                                                );
                                                assert!(after.next_run_at.is_none());
                                                if pre.expires_at.is_some() {
                                                    assert_eq!(
                                                        after.paused_reason.as_deref(),
                                                        Some("expired")
                                                    );
                                                    if is_meta {
                                                        meta_expiry_disable_hits += 1;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                ScheduledDeliverOutcome::Failed(err_msg) => {
                                    assert_eq!(after.run_count, pre.run_count);
                                    assert_eq!(
                                        after.consecutive_errors,
                                        pre.consecutive_errors + 1,
                                        "seed={seed} step={step}: consecutive_errors skipped for {id}"
                                    );
                                    assert_eq!(
                                        after.last_error.as_deref(),
                                        Some(err_msg.as_str())
                                    );
                                    if pre.consecutive_errors + 1 >= MAX_CONSECUTIVE_ERRORS {
                                        assert!(
                                            !after.enabled,
                                            "seed={seed} step={step}: 5-error circuit breaker skipped for {id}"
                                        );
                                        assert_eq!(
                                            after.paused_reason.as_deref(),
                                            Some("consecutive_errors")
                                        );
                                        assert!(after.next_run_at.is_none());
                                        if is_meta {
                                            meta_cb_trip_hits += 1;
                                        }
                                    } else if pre.kind == SessionScheduleKind::Cron
                                        && pre.next_run_at.is_none()
                                    {
                                        assert!(!after.enabled);
                                        assert!(after.next_run_at.is_none());
                                        if pre.expires_at.is_some() {
                                            assert_eq!(
                                                after.paused_reason.as_deref(),
                                                Some("expired")
                                            );
                                            if is_meta {
                                                meta_expiry_disable_hits += 1;
                                            }
                                        }
                                    }
                                }
                                ScheduledDeliverOutcome::Skipped(reason) => {
                                    assert_eq!(after.run_count, pre.run_count);
                                    assert_eq!(after.consecutive_errors, pre.consecutive_errors);
                                    assert!(after.last_error.is_none());
                                    if pre.kind == SessionScheduleKind::Once
                                        && !matches!(
                                            reason.as_str(),
                                            "rate_limited" | "busy_transition"
                                        )
                                    {
                                        assert!(!after.enabled);
                                        assert_eq!(after.paused_reason.as_deref(), Some("skipped"));
                                        assert!(after.next_run_at.is_none());
                                    } else if pre.kind == SessionScheduleKind::Cron
                                        && pre.next_run_at.is_none()
                                    {
                                        assert!(!after.enabled);
                                        assert!(after.next_run_at.is_none());
                                        if pre.expires_at.is_some() {
                                            assert_eq!(
                                                after.paused_reason.as_deref(),
                                                Some("expired")
                                            );
                                            if is_meta {
                                                meta_expiry_disable_hits += 1;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Global post-step invariant sweep across all schedules in the session.
                assert!(
                    hub.schedules.in_flight.lock().unwrap().is_empty(),
                    "seed={seed} step={step}: in_flight set leaked after finish_dispatch"
                );
                let after_all = hub.schedules.list(&hub, Some("s-chaos")).unwrap();
                let mut enabled_count = 0u32;
                for s in &after_all {
                    if s.enabled {
                        enabled_count += 1;
                    }
                    if let Some(mr) = s.max_runs {
                        assert!(
                            s.run_count <= mr,
                            "seed={seed} step={step}: schedule {} run_count {} exceeded max_runs {}",
                            s.id,
                            s.run_count,
                            mr
                        );
                        if s.run_count >= mr {
                            assert!(
                                !s.enabled,
                                "seed={seed} step={step}: schedule {} reached max_runs {} but stayed enabled",
                                s.id, mr
                            );
                        }
                    }
                    if s.consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                        assert!(
                            !s.enabled,
                            "seed={seed} step={step}: schedule {} hit {} errors but stayed enabled",
                            s.id, s.consecutive_errors
                        );
                    }
                }
                assert_eq!(
                    hub.info("s-chaos").unwrap().active_schedule_count,
                    enabled_count,
                    "seed={seed} step={step}: active_schedule_count diverged from SQLite"
                );
            }
        }

        // Verify the chaos suite actually covered every required state transition.
        assert!(meta_once_hits > 0, "must hit metadata-only in-flight edits on Once");
        assert!(meta_cron_hits > 0, "must hit metadata-only in-flight edits on Cron");
        assert!(
            meta_max_runs_disable_hits > 0,
            "must hit max_runs disable after metadata-only in-flight edit"
        );
        assert!(
            meta_expiry_disable_hits > 0,
            "must hit expires_at disable after metadata-only in-flight edit"
        );
        assert!(
            meta_cb_trip_hits > 0,
            "must hit 5-error circuit breaker trip after metadata-only in-flight edit"
        );
        assert!(
            timing_preserved_hits > 0,
            "must hit timing-change preservation against stale dispatch"
        );
        assert!(
            disabled_preserved_hits > 0,
            "must hit disabled-schedule preservation against stale dispatch"
        );
        assert!(
            deleted_no_orphan_hits > 0,
            "must hit in-flight delete with zero orphan run rows"
        );
        assert!(reclaim_blocked_hits > 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chaos_scheduler_concurrent_threads_in_flight_races() {
        const SEEDS: u64 = 24;
        const ROUNDS: usize = 16;

        let tmp = tempfile::tempdir().unwrap();
        let accounts = Arc::new(crate::accounts::test_manager(
            tmp.path().join("base"),
            tmp.path().join("home"),
        ));
        let mut base_settings = yi_proto::DaemonSettings {
            session_auto_rename: Some(false),
            ..Default::default()
        };
        base_settings.memory.enabled = false;
        crate::hub::test_stub_agent_binaries(&mut base_settings);

        for seed in 0..SEEDS {
            let mut rng = ChaosRng::new(0x7c7c_0000_0000_0000u64 ^ seed);
            let hub = Hub::with_accounts(
                crate::store::Store::open_memory().unwrap(),
                base_settings.clone(),
                accounts.clone(),
            );
            crate::hub::test_hold_launches(&hub);

            let mut clock = 1_766_480_000_000i64 + (seed as i64) * 3_600_000;
            hub.schedules.set_test_clock(Some(clock));
            let _rx = seed_main_session(
                &hub,
                "s-conc",
                yi_proto::SessionStatus::Idle,
                SessionMode::Structured,
                Some("bypass"),
            );

            let sched = hub
                .schedules
                .create(
                    &hub,
                    CreateScheduleInput {
                        session_id: "s-conc".into(),
                        name: Some("Concurrent Target".into()),
                        prompt: "Check".into(),
                        cron: if seed % 2 == 0 {
                            Some("*/5 * * * *".into())
                        } else {
                            None
                        },
                        delay_seconds: if seed % 2 == 0 { None } else { Some(60) },
                        run_at: None,
                        overlap_policy: Some(ScheduleOverlapPolicy::Skip),
                        max_runs: if seed % 2 == 0 { Some(3) } else { None },
                        expires_at: None,
                        enabled: Some(true),
                        created_by: "user".into(),
                    },
                )
                .unwrap()
                .schedule;

            for round in 0..ROUNDS {
                let cur = hub.schedules.get(&hub, &sched.id).unwrap();
                if !cur.enabled {
                    let revive = match cur.kind {
                        SessionScheduleKind::Once => UpdateScheduleInput {
                            id: sched.id.clone(),
                            delay_seconds: Some(60),
                            enabled: Some(true),
                            ..Default::default()
                        },
                        SessionScheduleKind::Cron => UpdateScheduleInput {
                            id: sched.id.clone(),
                            enabled: Some(true),
                            ..Default::default()
                        },
                    };
                    let _ = hub.schedules.update(&hub, revive).unwrap();
                }

                let cur = hub.schedules.get(&hub, &sched.id).unwrap();
                let due = cur.next_run_at.expect("enabled schedule must have next_run_at");
                clock = due.max(clock) + 500;
                hub.schedules.set_test_clock(Some(clock));

                let (claimed, _) = hub.schedules.claim_due(&hub);
                assert_eq!(claimed.len(), 1, "seed={seed} round={round}: expected 1 claim");
                let item = claimed.into_iter().next().unwrap();

                clock += 500;
                hub.schedules.set_test_clock(Some(clock));

                let outcome = match rng.next_usize(3) {
                    0 => ScheduledDeliverOutcome::Sent,
                    1 => ScheduledDeliverOutcome::Queued,
                    _ => ScheduledDeliverOutcome::Failed(format!("conc-err-{round}")),
                };

                let race_kind = rng.next_usize(4);
                let barrier = Arc::new(std::sync::Barrier::new(2));
                let (h1, b1) = (hub.clone(), barrier.clone());
                let (h2, b2) = (hub.clone(), barrier);
                let sid_target = sched.id.clone();

                let t_finish = tokio::task::spawn_blocking(move || {
                    b1.wait();
                    h1.schedules.finish_dispatch(&h1, item, outcome)
                });
                let t_race = tokio::task::spawn_blocking(move || {
                    b2.wait();
                    match race_kind {
                        0 => {
                            // Race finish_dispatch against metadata-only update
                            let _ = h2
                                .schedules
                                .update(
                                    &h2,
                                    UpdateScheduleInput {
                                        id: sid_target,
                                        name: Some(format!("Conc Meta {seed}-{round}")),
                                        ..Default::default()
                                    },
                                )
                                .unwrap();
                            0usize
                        }
                        1 => {
                            // Race finish_dispatch against disable
                            let _ = h2
                                .schedules
                                .update(
                                    &h2,
                                    UpdateScheduleInput {
                                        id: sid_target,
                                        enabled: Some(false),
                                        ..Default::default()
                                    },
                                )
                                .unwrap();
                            0usize
                        }
                        2 => {
                            // Race finish_dispatch against timing update
                            let _ = h2
                                .schedules
                                .update(
                                    &h2,
                                    UpdateScheduleInput {
                                        id: sid_target,
                                        delay_seconds: Some(300),
                                        ..Default::default()
                                    },
                                )
                                .unwrap();
                            0usize
                        }
                        _ => {
                            // Race finish_dispatch against concurrent claim_due (must never double-claim)
                            let (c2, _) = h2.schedules.claim_due(&h2);
                            c2.len()
                        }
                    }
                });

                let (r_fin, r_race) = tokio::join!(t_finish, t_race);
                let _ = r_fin.unwrap();
                let double_claimed = r_race.unwrap();
                assert_eq!(
                    double_claimed, 0,
                    "seed={seed} round={round}: concurrent claim_due double-claimed in-flight schedule"
                );
                assert!(
                    hub.schedules.in_flight.lock().unwrap().is_empty(),
                    "seed={seed} round={round}: in_flight leaked after concurrent finish"
                );

                let after = hub.schedules.get(&hub, &sched.id).unwrap();
                if race_kind == 0 {
                    assert_eq!(
                        after.name,
                        format!("Conc Meta {seed}-{round}"),
                        "seed={seed} round={round}: finish_dispatch clobbered concurrent metadata name update"
                    );
                }
                if race_kind == 1 {
                    assert!(
                        !after.enabled,
                        "seed={seed} round={round}: finish_dispatch re-enabled concurrently disabled schedule"
                    );
                }
                if race_kind == 2 {
                    assert_eq!(
                        after.kind,
                        SessionScheduleKind::Once,
                        "seed={seed} round={round}: finish_dispatch clobbered concurrent timing update to Once"
                    );
                }
                if let Some(mr) = after.max_runs {
                    assert!(
                        after.run_count <= mr,
                        "seed={seed} round={round}: run_count {} exceeded max_runs {}",
                        after.run_count,
                        mr
                    );
                    if after.run_count >= mr {
                        assert!(!after.enabled);
                    }
                }
                if after.consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    assert!(!after.enabled);
                }
                hub.schedules.sync_session_state(&hub, "s-conc");
                let expected_active = if after.enabled { 1 } else { 0 };
                assert_eq!(
                    hub.info("s-conc").unwrap().active_schedule_count,
                    expected_active,
                    "seed={seed} round={round}: active_schedule_count mismatch after sync"
                );
            }
        }
    }
}
