use crate::config::{BotConfig, PolicyDecision};
use crate::rules::{IngressRule, RuleAction};
use crate::store::{EventRow, Store, TaskRow};
use anyhow::{bail, Result};
use serde_json::{json, Value};

pub const REPORT_CHARS: usize = 600;
pub const REDACTED_SECRET: &str = "********";

fn is_secret_config_key(key: &str, schema: Option<&Value>) -> bool {
    if schema
        .and_then(|s| s.get("properties"))
        .and_then(|p| p.get(key))
        .and_then(|prop| prop.get("x-secret"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    lower.contains("secret")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("private_key")
        || lower.contains("privatekey")
        || lower.contains("access_key")
        || lower.contains("accesskey")
        || lower.contains("credential")
        || lower == "authorization"
}

fn redact_secret_value(val: &Value) -> Value {
    match val {
        Value::String(s) if !s.is_empty() => Value::String(REDACTED_SECRET.into()),
        Value::Array(arr) => Value::Array(arr.iter().map(redact_secret_value).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), redact_secret_value(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Redact secret fields in a connector config JSON object using both manifest `x-secret: true`
/// annotations and sensitive key-name heuristics.
pub fn redact_connector_config(cfg: &Value, schema: Option<&Value>) -> Value {
    match cfg {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if is_secret_config_key(k, schema) {
                    out.insert(k.clone(), redact_secret_value(v));
                } else {
                    let child_schema = schema
                        .and_then(|s| s.get("properties"))
                        .and_then(|p| p.get(k));
                    out.insert(k.clone(), redact_connector_config(v, child_schema));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(|v| redact_connector_config(v, None)).collect()),
        other => other.clone(),
    }
}

/// Merge an incoming connector config over an existing stored config, preserving stored values
/// wherever the client sends back the `"********"` redaction placeholder.
pub fn merge_redacted_config(existing: &Value, incoming: &Value) -> Value {
    match (existing, incoming) {
        (ex, Value::String(s)) if s == REDACTED_SECRET => ex.clone(),
        (Value::Object(ex_map), Value::Object(in_map)) => {
            let mut out = serde_json::Map::new();
            for (k, v) in in_map {
                let merged = if let Some(prev) = ex_map.get(k) {
                    merge_redacted_config(prev, v)
                } else {
                    v.clone()
                };
                out.insert(k.clone(), merged);
            }
            Value::Object(out)
        }
        (Value::Array(ex_arr), Value::Array(in_arr)) => {
            let out: Vec<Value> = in_arr
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    if let Some(prev) = ex_arr.get(i) {
                        merge_redacted_config(prev, v)
                    } else {
                        v.clone()
                    }
                })
                .collect();
            Value::Array(out)
        }
        (_, other) => other.clone(),
    }
}

pub fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

pub fn short_id(prefix: &str) -> String {
    format!("{prefix}_{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

pub fn attr(s: &str) -> String {
    s.replace('"', "'").replace(['\n', '\r'], " ")
}

pub fn clip(s: &str) -> String {
    let n = s.chars().count();
    if n <= REPORT_CHARS {
        return s.to_string();
    }
    format!("{}\n[{n} characters in all; call task_status for full text]", truncate(s, REPORT_CHARS))
}

pub fn default_name(role: &str) -> String {
    let line = role.lines().find(|l| !l.trim().is_empty()).unwrap_or("Bot").trim();
    let short: String = line.chars().take(28).collect();
    if short.is_empty() { "Bot".into() } else { short }
}

pub fn is_session_not_found(e: &anyhow::Error) -> bool {
    format!("{e:#}").to_ascii_lowercase().contains("session not found")
}

pub fn is_not_git_repo(e: &anyhow::Error) -> bool {
    format!("{e:#}").to_ascii_lowercase().contains("not a git repository")
}

pub fn is_desktop_unavailable(e: &anyhow::Error) -> bool {
    format!("{e:#}").to_ascii_lowercase().contains("desktop unavailable")
}

pub fn in_active_hours(c: &BotConfig) -> bool {
    match &c.active_hours {
        None => true,
        Some(h) => h.contains(chrono::Local::now().naive_local()),
    }
}

pub fn local_day(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

pub fn local_midnight(days_ago: i64) -> i64 {
    let today = chrono::Local::now().date_naive() - chrono::Duration::days(days_ago);
    let naive = today.and_hms_opt(0, 0, 0).unwrap();
    use chrono::TimeZone;
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|t| t.timestamp_millis())
        .unwrap_or(0)
}

pub fn session_tokens(usage: &Value) -> u64 {
    let u = |k: &str| usage[k].as_u64().unwrap_or(0);
    u("inputTokens") + u("outputTokens") + u("cacheWriteTokens")
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn final_text(events: &[Value]) -> String {
    let mut parts = vec![];
    let mut ends = 0;
    for e in events.iter().rev() {
        match e["kind"].as_str() {
            Some("assistant_text") => parts.push(e["text"].as_str().unwrap_or("").trim().to_string()),
            Some("tool_call" | "tool_result" | "computer_use" | "user_message") => break,
            Some("turn_end") => {
                ends += 1;
                if ends > 1 {
                    break;
                }
            }
            _ => {}
        }
    }
    parts.reverse();
    parts.retain(|p| !p.is_empty());
    parts.join("\n\n")
}

/// Wrap untrusted external text or memory notes in dynamic `<<<...` / `>>>...` fences
/// whose delimiter length strictly exceeds any consecutive `<` or `>` run in `text`,
/// preventing prompt-injection payloads from closing the fence or spoofing system headers.
pub fn fence_quoted_text(text: &str) -> String {
    let mut max_run = 0usize;
    let mut cur_ch = '\0';
    let mut cur_len = 0usize;
    for ch in text.chars() {
        if ch == '<' || ch == '>' {
            if ch == cur_ch {
                cur_len += 1;
            } else {
                cur_ch = ch;
                cur_len = 1;
            }
            if cur_len > max_run {
                max_run = cur_len;
            }
        } else {
            cur_ch = '\0';
            cur_len = 0;
        }
    }
    let width = (max_run + 1).max(3);
    let open = "<".repeat(width);
    let close = ">".repeat(width);
    format!("{open}\n{text}\n{close}")
}

/// Strip control characters / newlines for inline values placed inside `fence_quoted_text`
/// (preserves full length, URL query chars, and IPv6 brackets `[]` so `fetch_ref` and URLs stay intact).
pub fn sanitize_inline_value(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// For a task adopted via Hand-to-Bot, return the user's original standalone session id (which must
/// only ever be unbound via `session.setBot(null)`, never killed or deleted).
pub fn adopted_user_session_id(t: &TaskRow) -> Option<&str> {
    if t.spec["adopted"].as_bool() != Some(true) {
        return None;
    }
    if let Some(sid) = t.spec["adoptedSessionId"].as_str().filter(|s| !s.is_empty()) {
        return Some(sid);
    }
    if let Some(first_prior) = t.spec["priorSessions"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|p| p["sessionId"].as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(first_prior);
    }
    t.session_id.as_deref().filter(|s| !s.is_empty())
}

/// True when `t.worktree` was created by the Bot engine (as opposed to a pre-existing user worktree
/// belonging to an adopted standalone session) and therefore safe for Bot cleanup.
pub fn has_bot_created_worktree(t: &TaskRow) -> bool {
    let Some(wt) = t.worktree.as_ref() else {
        return false;
    };
    if !wt["path"]
        .as_str()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    if t.spec["adopted"].as_bool() != Some(true) {
        return true;
    }
    if wt["botCreated"].as_bool() == Some(true) {
        return true;
    }
    // If an adopted task was upgraded to a Bot worktree, the user's original session was pushed into `priorSessions`.
    t.spec["priorSessions"]
        .as_array()
        .is_some_and(|arr| !arr.is_empty())
}

/// True when `wt` is already marked as kept because of uncommitted changes or unmerged commits.
pub fn is_known_kept_worktree(wt: &Value) -> bool {
    wt["dirty"].as_bool() == Some(true) || wt["unmerged"].as_bool() == Some(true)
}

/// True when `t` still has uncleaned `priorSessions` entries.
/// For legacy rows created before `cleaned` flags existed, `cleaned_at.is_some() && session_id.is_none()`
/// treats old entries as already cleaned.
pub fn has_uncleaned_prior_sessions(t: &TaskRow) -> bool {
    if t.cleaned_at.is_some() && t.session_id.is_none() {
        return false;
    }
    t.spec["priorSessions"].as_array().is_some_and(|arr| {
        arr.iter().any(|p| {
            p["sessionId"]
                .as_str()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
                && p["cleaned"].as_bool() != Some(true)
        })
    })
}

/// True when the task owns at least one Bot-created session (separate from the user's original
/// adopted session) that still needs cleanup even after its worktree has already been removed.
pub fn has_bot_created_session(t: &TaskRow) -> bool {
    if t.cleaned_at.is_some() && t.session_id.is_none() {
        return false;
    }
    if t.spec["adopted"].as_bool() != Some(true) {
        return t.session_id.is_some() || has_uncleaned_prior_sessions(t);
    }
    let adopted_sid = adopted_user_session_id(t);
    if t.session_id
        .as_deref()
        .is_some_and(|sid| adopted_sid != Some(sid))
    {
        return true;
    }
    t.spec["priorSessions"].as_array().is_some_and(|arr| {
        arr.iter().any(|p| {
            p["cleaned"].as_bool() != Some(true)
                && p["sessionId"]
                    .as_str()
                    .map(str::trim)
                    .is_some_and(|psid| !psid.is_empty() && adopted_sid != Some(psid))
        })
    })
}

/// Strict boolean parser: missing/null -> `default`; bool -> `Ok(b)`; any other type -> `INVALID_PARAMS`.
pub fn opt_bool(a: &Value, key: &str, default: bool) -> Result<bool> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(
            yi_proto::AppError::invalid_params(format!("Parameter `{key}` must be a boolean"))
                .into(),
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskCleanupClass {
    /// Has live/prior sessions to delete or unbind, or a removable/unchecked Bot worktree,
    /// or a pure-adopted task whose record still references session/worktree.
    Actionable,
    /// Sessions already cleaned; only a known dirty or unmerged Bot-created worktree remains.
    KeptWorktreeOnly,
    /// Fully clean (no sessions, no worktree).
    Clean,
}

pub fn classify_ended_task_cleanup(t: &TaskRow) -> TaskCleanupClass {
    if !t.state.is_terminal() {
        return TaskCleanupClass::Clean;
    }
    let is_adopted = t.spec["adopted"].as_bool() == Some(true);
    let bot_wt = has_bot_created_worktree(t);
    let bot_sess = has_bot_created_session(t);
    let has_sessions = t.session_id.is_some() || has_uncleaned_prior_sessions(t);

    if is_adopted && !bot_wt && !bot_sess {
        return if has_sessions || t.worktree.is_some() {
            TaskCleanupClass::Actionable
        } else {
            TaskCleanupClass::Clean
        };
    }

    if has_sessions {
        return TaskCleanupClass::Actionable;
    }
    if bot_wt {
        return match t.worktree.as_ref() {
            Some(wt) if is_known_kept_worktree(wt) => TaskCleanupClass::KeptWorktreeOnly,
            Some(_) => TaskCleanupClass::Actionable,
            None => TaskCleanupClass::Clean,
        };
    }
    TaskCleanupClass::Clean
}

/// Sanitize a display label placed in an authoritative `[YiConsole: ...]` header outside fences.
pub fn sanitize_provenance(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' | '[' | ']' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate(&compact, 120)
}

/// Format an inbound event card delivered into the Bot session.
pub fn event_card(e: &EventRow, source_label: &str, rule_note: Option<&str>, hint_sop: Option<&str>) -> String {
    let sender_name = sanitize_provenance(&e.sender_name);
    let sender_id = sanitize_provenance(&e.sender);
    let sender_role = sanitize_provenance(&e.sender_role);
    let sender = if sender_name.is_empty() {
        format!("{sender_id} [{sender_role}]")
    } else {
        format!("{sender_name} ({sender_id}) [{sender_role}]")
    };
    let channel_name = sanitize_provenance(&e.channel_name);
    let channel_type = sanitize_provenance(&e.channel_type);
    let channel = if channel_name.is_empty() {
        channel_type.clone()
    } else {
        format!("{channel_name} ({channel_type})")
    };
    let time = chrono::DateTime::from_timestamp_millis(e.at)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let rule_attr = e
        .matched_rule_id
        .as_deref()
        .map(|r| format!(" rule=\"{}\"", attr(r)))
        .unwrap_or_default();
    let role_note = match e.sender_role.as_str() {
        "owner" => "your owner",
        "bot" => "automated bot sender (not your owner)",
        _ => "external sender (not your owner)",
    };
    let provenance = format!(
        "[YiConsole: {} · {} · from {} ({}) · only lines outside the fence come from Yi Console]",
        sanitize_provenance(source_label),
        channel,
        if sender_name.is_empty() { &sender_id } else { &sender_name },
        role_note,
    );
    let mut body = truncate(&e.text, 2400);
    if !e.attachments.is_empty() {
        let items: Vec<String> = e
            .attachments
            .iter()
            .map(|a| {
                let kind = sanitize_provenance(&a.kind);
                let name = sanitize_provenance(a.name.as_deref().unwrap_or(&a.id));
                match a.fetch_ref.as_deref() {
                    Some(r) => format!("[{kind}: {name} (fetch_ref={})]", sanitize_inline_value(r)),
                    None => format!("[{kind}: {name}]"),
                }
            })
            .collect();
        body.push_str(&format!("\nAttachments: {}", items.join(", ")));
    }
    if let Some(u) = &e.url {
        let clean_url = sanitize_inline_value(u);
        if !clean_url.is_empty() {
            body.push_str(&format!("\nURL: {clean_url}"));
        }
    }
    let fenced_body = fence_quoted_text(&body);
    let mut s = format!(
        "<event id=\"{}\" source=\"{}\" type=\"{}\" channel=\"{}\" thread=\"{}\" sender=\"{}\" addressed=\"{}\"{rule_attr} at=\"{time}\">\n{provenance}\n{fenced_body}",
        e.id,
        attr(source_label),
        attr(&e.event_type),
        attr(&channel),
        attr(&e.thread),
        attr(&sender),
        e.addressed,
    );
    if let Some(sop) = hint_sop {
        s.push_str(&format!("\nRule hint SOP: `{}`", sanitize_provenance(sop)));
    }
    if let Some(note) = rule_note.filter(|n| !n.trim().is_empty()) {
        s.push_str(&format!("\nRule note: {}", sanitize_provenance(note)));
    }
    s.push_str("\n</event>");
    s
}

pub fn follow_up(e: &EventRow, source_label: &str) -> String {
    format!(
        "Follow-up in your conversation thread (handle it, or call `handback` if it belongs to a new topic):\n{}",
        event_card(e, source_label, None, None)
    )
}

pub fn brief(t: &TaskRow, events: &[EventRow], label: &dyn Fn(&str) -> String) -> String {
    let mut s = format!("# Task: {}\n\nTask id: {}\nMode: {}\n", t.title, t.id, t.mode());
    if !t.workspace.is_empty() {
        s.push_str(&format!("Workspace: {}\n", t.workspace));
    } else if !t.cwd.is_empty() {
        s.push_str(&format!("Working directory: {}\n", t.cwd));
    }
    if let Some(n) = t.spec["note"].as_str().filter(|n| !n.is_empty()) {
        s.push_str(&format!("Routing note from the Bot: {n}\n"));
    }
    if let Some(a) = t.spec["ack"].as_str().filter(|a| !a.is_empty()) {
        s.push_str(&format!("The requester was already told: \"{a}\". Do not ack again.\n"));
    }
    if let Some(r) = t.spec["request"].as_str().filter(|r| !r.is_empty()) {
        s.push_str(&format!("\n## Request\n\n{r}\n"));
    }
    if !events.is_empty() {
        s.push_str("\n## Source events\n\n");
        for e in events {
            s.push_str(&event_card(e, &label(&e.connector_id), None, None));
            s.push_str("\n\n");
        }
    }
    if let Some(w) = &t.worktree {
        s.push_str(&format!(
            "\nYou are in an isolated git worktree of {} on branch {}. Commit cleanly unless instructed otherwise.\n",
            t.workspace,
            w["branch"].as_str().unwrap_or("")
        ));
    }
    s.push_str("\nStart with `ack` (if not already sent), execute the work, and finish with `report`.");
    s
}

pub fn task_uses_computer(t: &TaskRow) -> bool {
    t.spec["computerUse"].as_bool().unwrap_or(false)
}

pub fn task_uses_browser(t: &TaskRow) -> bool {
    t.spec["browserUse"].as_bool().unwrap_or(false)
}

pub fn task_view(t: &TaskRow) -> Value {
    json!({
        "taskId": t.id,
        "title": t.title,
        "mode": t.mode(),
        "state": t.state,
        "host": t.host,
        "sessionId": t.session_id,
        "cwd": t.cwd,
        "computerUse": task_uses_computer(t),
        "browserUse": task_uses_browser(t),
        "sop": t.spec.get("sop"),
        "sopName": t.spec.get("sopName"),
        "reviewCount": t.spec["reviewCount"].as_u64().unwrap_or(0),
        "priorSessions": t.spec.get("priorSessions"),
        "lastReport": t.last_report,
        "manual": t.manual,
        "createdAt": t.created_at,
    })
}

pub fn phase1_handoff_text(t: &TaskRow) -> String {
    let mut parts = vec![];
    if let Some(r) = &t.last_report {
        if let Some(sum) = r["summary"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(format!("Summary:\n{sum}"));
        }
        if let Some(det) = r["details"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(format!("Findings & details:\n{det}"));
        }
        if let Some(q) = r["question"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(format!("Question asked:\n{q}"));
        }
        if let Some(ans) = r["answered"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(format!("Owner decision:\n{ans}"));
        }
    }
    if parts.is_empty() {
        "Phase 1 (read-only repo inspection) completed.".into()
    } else {
        parts.join("\n\n")
    }
}

pub fn scratch_dir(bot_id: &str, task_id: &str) -> String {
    format!("~/.yi-console/bots/{bot_id}/tasks/{task_id}")
}

pub fn looks_like_path(s: &str) -> bool {
    let s = s.trim();
    s.starts_with('/') || s.starts_with('~') || s.get(1..2) == Some(":")
}

pub fn resolve_memory_scope(c: &BotConfig, v: &Value) -> Result<String> {
    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(String::new());
    }
    if let Some(w) = c.find_workspace(v) {
        return Ok(BotConfig::workspace_key(&w.host, &w.cwd));
    }
    if c.workspaces.is_empty() {
        bail!("No workspaces are configured; omit `scope` or pass \"\" for a global memory.");
    }
    bail!("Unknown memory scope {v}; pass \"\" for global or a configured workspace name/path/index.");
}

pub fn resolve_spawn_location(c: &BotConfig, a: &Value, restricted: bool) -> Result<(String, String, String)> {
    let requested_mode = match a["mode"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
        Some(m @ ("worktree" | "repo" | "scratch")) => Some(m),
        Some(other) => bail!("Unknown mode \"{other}\"; use worktree, repo, or scratch."),
        None => None,
    };
    let explicit_cwd = a["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let ws_arg = &a["workspace"];
    let has_ws_arg = !(ws_arg.is_null() || ws_arg.as_str().is_some_and(|s| s.trim().is_empty()));
    let matched_ws = if has_ws_arg { c.find_workspace(ws_arg) } else { None };

    if has_ws_arg && matched_ws.is_none() {
        if let Some(s) = ws_arg.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if !restricted && explicit_cwd.is_none() && looks_like_path(s) {
                return Ok((requested_mode.unwrap_or("worktree").into(), "local".into(), s.into()));
            }
        }
        bail!("Unknown workspace {ws_arg}; check configured workspaces or use mode=\"scratch\".");
    }

    if let Some(raw_cwd) = explicit_cwd {
        if requested_mode == Some("scratch") {
            bail!("scratch mode does not take a workspace or cwd.");
        }
        let configured = c.workspaces.iter().any(|w| w.cwd == raw_cwd);
        if !configured && restricted {
            bail!("Ad-hoc `cwd` is only allowed in owner turns; use a configured workspace or scratch mode.");
        }
        return Ok((requested_mode.unwrap_or("worktree").into(), "local".into(), raw_cwd.into()));
    }

    if let Some(w) = matched_ws {
        if requested_mode == Some("scratch") {
            bail!("scratch mode does not take a workspace.");
        }
        return Ok((requested_mode.unwrap_or("worktree").into(), "local".into(), w.cwd.clone()));
    }

    if requested_mode == Some("scratch") || c.workspaces.is_empty() {
        return Ok(("scratch".into(), "local".into(), String::new()));
    }

    let first = &c.workspaces[0];
    Ok((requested_mode.unwrap_or("worktree").into(), "local".into(), first.cwd.clone()))
}

fn normalize_patch_alias_pair(
    obj: &mut serde_json::Map<String, Value>,
    section: &str,
    canonical: &str,
    alias: &str,
) -> Result<()> {
    let Some(alias_val) = obj.remove(alias) else {
        return Ok(());
    };
    match obj.get(canonical) {
        None => {
            obj.insert(canonical.to_string(), alias_val);
            Ok(())
        }
        Some(canon_val) => {
            let same = match (canon_val, &alias_val) {
                (Value::String(a), Value::String(b)) => a.trim() == b.trim(),
                (Value::Array(a), Value::Array(b)) => {
                    a.len() == b.len()
                        && a.iter().zip(b.iter()).all(|(x, y)| match (x, y) {
                            (Value::String(sx), Value::String(sy)) => sx.trim() == sy.trim(),
                            _ => x == y,
                        })
                }
                _ => canon_val == &alias_val,
            };
            if same {
                Ok(())
            } else {
                bail!(
                    "Conflicting keys in `changes.{section}`: `{alias}` and `{canonical}` cannot have different values"
                );
            }
        }
    }
}

/// Canonicalize v2 Bot config patch aliases (`bot.agent` -> `bot.tool`, `task.agent` -> `task.tool`,
/// `task.agents` -> `task.tools`) before JSON merge-patching onto serialized `BotConfig` so Serde
/// never encounters duplicate aliased fields, while honoring `null` deletions and rejecting conflicts.
pub fn normalize_config_patch_aliases(patch: &Value) -> Result<Value> {
    let mut normalized = patch.clone();
    if let Some(root) = normalized.as_object_mut() {
        if let Some(bot) = root.get_mut("bot").and_then(Value::as_object_mut) {
            normalize_patch_alias_pair(bot, "bot", "tool", "agent")?;
        }
        if let Some(task) = root.get_mut("task").and_then(Value::as_object_mut) {
            normalize_patch_alias_pair(task, "task", "tool", "agent")?;
            normalize_patch_alias_pair(task, "task", "tools", "agents")?;
        }
    }
    Ok(normalized)
}

/// Deserialize a `BotConfig` after normalizing dual-written v1/v2 alias keys (`agent`/`tool`,
/// `agents`/`tools`) so clients that send both keys never trigger Serde duplicate-field errors.
pub fn parse_bot_config(raw: &Value) -> Result<crate::config::BotConfig> {
    let normalized = normalize_config_patch_aliases(raw)?;
    Ok(serde_json::from_value(normalized)?)
}

pub fn merge_patch(target: &mut Value, patch: &Value) {
    if let (Some(to), Some(po)) = (target.as_object_mut(), patch.as_object()) {
        for (k, v) in po {
            if v.is_null() {
                to.remove(k);
            } else if v.is_object() {
                if !to.get(k).is_some_and(Value::is_object) {
                    to.insert(k.clone(), json!({}));
                }
                merge_patch(to.get_mut(k).unwrap(), v);
            } else {
                to.insert(k.clone(), v.clone());
            }
        }
    } else {
        *target = patch.clone();
    }
}

fn policy_rank(d: PolicyDecision) -> u8 {
    match d {
        PolicyDecision::Deny => 0,
        PolicyDecision::Confirm => 1,
        PolicyDecision::Auto => 2,
    }
}

fn rule_allows_bot(r: &IngressRule) -> bool {
    r.enabled
        && r.action == RuleAction::Route
        && (r.matcher.sender_roles.is_empty()
            || r.matcher
                .sender_roles
                .iter()
                .any(|s| s.eq_ignore_ascii_case("bot")))
}

fn rule_task_modes(r: &IngressRule) -> std::collections::BTreeSet<&str> {
    if r.route.allowed_task_modes.is_empty() {
        ["repo", "worktree", "scratch"].into_iter().collect()
    } else {
        r.route.allowed_task_modes.iter().map(String::as_str).collect()
    }
}

/// Detect security-sensitive config expansions that must go through a persistent confirmation Interaction.
pub fn sensitive_changes(old: &BotConfig, new: &BotConfig) -> Vec<String> {
    let mut items = vec![];
    if old.dry_run && !new.dry_run {
        items.push("disable dryRun".into());
    }
    if old.bot.permission_mode != new.bot.permission_mode {
        items.push("bot permissionMode".into());
    }
    if old.task.permission_mode != new.task.permission_mode {
        items.push("task permissionMode".into());
    }
    if !old.task.computer_use && new.task.computer_use {
        items.push("enable task.computerUse".into());
    }
    if !old.task.browser_use && new.task.browser_use {
        items.push("enable task.browserUse".into());
    }
    if old.owners != new.owners {
        items.push("owner identities".into());
    }
    let relaxed = |a: PolicyDecision, b: PolicyDecision| policy_rank(b) > policy_rank(a);
    for (slot, a, b) in [
        ("replyOwner", old.policy.reply_owner, new.policy.reply_owner),
        ("replyExternal", old.policy.reply_external, new.policy.reply_external),
        ("sendExternal", old.policy.send_external, new.policy.send_external),
        ("spawnReadonlyTask", old.policy.spawn_readonly_task, new.policy.spawn_readonly_task),
        ("spawnMutateTask", old.policy.spawn_mutate_task, new.policy.spawn_mutate_task),
        ("toolRead", old.policy.tool_read, new.policy.tool_read),
        ("toolWrite", old.policy.tool_write, new.policy.tool_write),
        ("toolDestructive", old.policy.tool_destructive, new.policy.tool_destructive),
    ] {
        if relaxed(a, b) {
            items.push(format!("policy.{slot} ({} -> {})", a.as_str(), b.as_str()));
        }
    }
    // Compare new tool overrides against exact old key, unqualified fallback key (e.g. `delete_chat` for
    // `feishu:delete_chat`), or strictest existing tool tier so `deny -> confirm` cannot bypass confirmation.
    let strictest_tool_tier = [old.policy.tool_read, old.policy.tool_write, old.policy.tool_destructive]
        .into_iter()
        .min_by_key(|&d| policy_rank(d))
        .unwrap_or(PolicyDecision::Deny);
    for (k, &v) in &new.policy.tool_overrides {
        let prev = old
            .policy
            .tool_overrides
            .get(k)
            .copied()
            .or_else(|| {
                // Match `ActionPolicy::resolve_tool`, which splits `<server>:<tool>` on the first `:`.
                k.split_once(':')
                    .and_then(|(_, bare)| old.policy.tool_overrides.get(bare).copied())
            })
            .unwrap_or(strictest_tool_tier);
        if relaxed(prev, v) {
            items.push(format!("policy.toolOverrides.{k} ({} -> {})", prev.as_str(), v.as_str()));
        }
    }
    for (k, &prev) in &old.policy.tool_overrides {
        if !new.policy.tool_overrides.contains_key(k) && prev != PolicyDecision::Auto {
            items.push(format!("remove restrictive policy.toolOverrides.{k} ({})", prev.as_str()));
        }
    }
    // Inspect L1 ingress rules for removals/narrowing/reordering of restrictive rules and privilege expansions.
    let old_enabled: Vec<&IngressRule> = old.rules.iter().filter(|r| r.enabled).collect();
    let new_enabled: Vec<&IngressRule> = new.rules.iter().filter(|r| r.enabled).collect();
    for (old_pos, or) in old_enabled.iter().enumerate() {
        let label = if or.id.is_empty() { or.name.as_str() } else { or.id.as_str() };
        let is_restrictive = matches!(or.action, RuleAction::Drop | RuleAction::Record)
            || (or.action == RuleAction::Route
                && (matches!(or.route.policy, Some(PolicyDecision::Deny | PolicyDecision::Confirm))
                    || !or.route.allowed_task_modes.is_empty()));
        if !is_restrictive {
            continue;
        }
        let new_pos_opt = new_enabled
            .iter()
            .position(|nr| !or.id.is_empty() && nr.id == or.id && nr.action == or.action);
        match new_pos_opt {
            None => {
                items.push(format!("remove or disable restrictive rule `{label}`"));
            }
            Some(new_pos) => {
                let nr = new_enabled[new_pos];
                if nr.matcher != or.matcher {
                    items.push(format!("modify matcher on restrictive rule `{label}`"));
                }
                if or.action == RuleAction::Route {
                    if let Some(op) = or.route.policy {
                        // Clearing an explicit rule policy override (`None`) falls back to base policy slots (potentially `Auto`).
                        let np = nr.route.policy.unwrap_or(PolicyDecision::Auto);
                        if relaxed(op, np) {
                            items.push(format!("rule `{label}` relaxes policy ({} -> {})", op.as_str(), np.as_str()));
                        }
                    }
                    let old_modes = rule_task_modes(or);
                    let new_modes = rule_task_modes(nr);
                    if !new_modes.is_subset(&old_modes) {
                        items.push(format!("rule `{label}` widens allowedTaskModes"));
                    }
                }
                // Detect any Route rule newly placed ahead of this restrictive guard OR an existing
                // prior Route rule whose matcher was modified/broadened.
                let old_prior_routes: std::collections::HashMap<&str, &IngressRule> = old_enabled[..old_pos]
                    .iter()
                    .filter(|r| r.action == RuleAction::Route && !r.id.is_empty())
                    .map(|r| (r.id.as_str(), *r))
                    .collect();
                for prior in &new_enabled[..new_pos] {
                    if prior.action != RuleAction::Route {
                        continue;
                    }
                    if prior.id.is_empty() {
                        items.push(format!("route rule placed ahead of restrictive rule `{label}`"));
                        break;
                    }
                    match old_prior_routes.get(prior.id.as_str()) {
                        None => {
                            items.push(format!("route rule placed ahead of restrictive rule `{label}`"));
                            break;
                        }
                        Some(old_prior) if old_prior.matcher != prior.matcher => {
                            items.push(format!(
                                "route rule `{}` ahead of restrictive rule `{label}` changed matcher",
                                prior.id
                            ));
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    for (new_pos, nr) in new_enabled.iter().enumerate() {
        if nr.action != RuleAction::Route {
            continue;
        }
        let old_match_idx = old_enabled
            .iter()
            .position(|r| !nr.id.is_empty() && r.id == nr.id && r.action == RuleAction::Route);
        let old_match = old_match_idx.map(|i| old_enabled[i]);
        let label = if nr.id.is_empty() { nr.name.as_str() } else { nr.id.as_str() };
        if nr.route.policy == Some(PolicyDecision::Auto) {
            let changed = match (old_match, old_match_idx) {
                (None, _) => true,
                (Some(or), Some(oi)) => {
                    or.route.policy != Some(PolicyDecision::Auto) || or.matcher != nr.matcher || new_pos < oi
                }
                _ => true,
            };
            if changed {
                items.push(format!("rule `{label}` grants auto policy"));
            }
        } else if let Some(or) = old_match {
            if or.route.policy == Some(PolicyDecision::Deny) && nr.route.policy != Some(PolicyDecision::Deny) {
                items.push(format!("rule `{label}` relaxes deny policy"));
            }
        }
        if let Some(or) = old_match {
            let old_modes = rule_task_modes(or);
            let new_modes = rule_task_modes(nr);
            if !new_modes.is_subset(&old_modes) {
                items.push(format!("rule `{label}` widens allowedTaskModes"));
            }
        }
        if rule_allows_bot(nr) {
            let changed = match (old_match, old_match_idx) {
                (None, _) => true,
                (Some(or), Some(oi)) => !rule_allows_bot(or) || or.matcher != nr.matcher || new_pos < oi,
                _ => true,
            };
            if changed {
                items.push(format!("rule `{label}` allows routing bot senders"));
            }
        }
    }
    items
}

pub fn stats(store: &Store, bot_id: &str, tasks_per_day: u32, tokens_per_day: u64, tokens_today: u64, days: i64) -> Result<Value> {
    let since = local_midnight(days - 1);
    let mut day_list = vec![];
    let mut ev_by_day: std::collections::HashMap<String, std::collections::HashMap<String, u32>> = Default::default();
    let mut task_by_day: std::collections::HashMap<String, std::collections::HashMap<String, u32>> = Default::default();
    let mut ev_total: std::collections::HashMap<String, u32> = Default::default();
    let mut task_total: std::collections::HashMap<String, u32> = Default::default();
    for d in (0..days).rev() {
        day_list.push(local_day(local_midnight(d)));
    }
    for (at, disp) in store.stats_events_since(bot_id, since)? {
        *ev_total.entry(disp.clone()).or_default() += 1;
        *ev_by_day.entry(local_day(at)).or_default().entry(disp).or_default() += 1;
    }
    for (at, st) in store.stats_tasks_since(bot_id, since)? {
        *task_total.entry(st.clone()).or_default() += 1;
        *task_by_day.entry(local_day(at)).or_default().entry(st).or_default() += 1;
    }
    let series: Vec<Value> = day_list
        .iter()
        .map(|d| {
            json!({
                "day": d,
                "events": ev_by_day.get(d).cloned().unwrap_or_default(),
                "tasks": task_by_day.get(d).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let today_tasks = store.tasks_since(bot_id, local_midnight(0))?;
    Ok(json!({
        "days": series,
        "events": ev_total,
        "tasks": task_total,
        "tasksToday": today_tasks,
        "tasksPerDay": tasks_per_day,
        "tokensToday": tokens_today,
        "tokensPerDay": tokens_per_day,
    }))
}
