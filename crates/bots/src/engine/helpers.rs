use super::{Inbox, TurnTrust, REPORT_CHARS};
use crate::config::{Accept, BotConfig};
use crate::store::{EventRow, Store, TaskRow};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use yi_proto::{error_codes, AppError};

/// Run a connector call off the async threads: WASM instances answer through a channel and may do HTTP meanwhile
pub(super) async fn blocking<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Result<R> {
    tokio::task::spawn_blocking(f).await.map_err(|e| {
        anyhow::Error::from(
            AppError::coded(
                error_codes::INTERNAL,
                "connector.callFailed",
                format!("Connector call failed: {e}"),
            )
            .param("cause", e.to_string()),
        )
    })
}

pub(super) fn is_session_not_found(e: &anyhow::Error) -> bool {
    yi_client::error_code(e) == Some(error_codes::NOT_FOUND)
        || yi_client::error_detail(e).is_some_and(|d| d.key == "session.notFound")
        || format!("{e:#}").to_ascii_lowercase().contains("session not found")
}

pub(super) fn is_already_exists(e: &anyhow::Error) -> bool {
    yi_client::error_code(e) == Some(error_codes::ALREADY_EXISTS)
        || yi_client::error_detail(e).is_some_and(|d| d.key == "fs.alreadyExists" || d.key == "git.branchAlreadyExists")
        || format!("{e:#}").to_ascii_lowercase().contains("already exists")
}

pub(super) fn is_not_git_repo(e: &anyhow::Error) -> bool {
    yi_client::error_detail(e).is_some_and(|d| d.key == "git.notRepo")
        || format!("{e:#}").to_ascii_lowercase().contains("not a git repository")
}

pub(super) fn is_desktop_unavailable(e: &anyhow::Error) -> bool {
    yi_client::error_detail(e).is_some_and(|d| d.key.starts_with("computerUse.desktopUnavailable"))
        || format!("{e:#}").to_ascii_lowercase().contains("desktop unavailable")
}

pub(super) fn is_worktree_not_found(e: &anyhow::Error) -> bool {
    yi_client::error_code(e) == Some(error_codes::NOT_FOUND)
        || yi_client::error_detail(e).is_some_and(|d| d.key == "git.worktreeNotFound")
        || format!("{e:#}").to_ascii_lowercase().contains("worktree not found")
}

pub fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

pub(super) fn short_id(prefix: &str) -> String {
    format!("{prefix}_{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
}

/// A task's text for a report card: long text is cut, with a pointer to the full text
pub(super) fn clip(s: &str) -> String {
    let n = s.chars().count();
    if n <= REPORT_CHARS {
        return s.to_string();
    }
    format!("{}\n[{n} characters in all; task_status gives the full text]", truncate(s, REPORT_CHARS))
}

/// The assistant text a session's history ends with: the text blocks after its last tool call, user message or
/// the end of the turn before
pub(super) fn final_text(events: &[Value]) -> String {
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

pub(super) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

pub(super) fn attr(s: &str) -> String {
    s.replace('"', "'").replace(['\n', '\r'], " ")
}

/// An event as the Bot sees it
pub(super) fn card(e: &EventRow, explicit: bool, source: &str) -> String {
    let sender = if e.sender_name.is_empty() { e.sender.clone() } else { format!("{} ({})", e.sender_name, e.sender) };
    let mut s = format!(
        "<event id=\"{}\" source=\"{}\" thread=\"{}\" sender=\"{}\" kind=\"{}\" at=\"{}\">\n{}",
        e.id,
        attr(source),
        attr(&e.thread),
        attr(&sender),
        if explicit { "explicit" } else { "ambient" },
        chrono::DateTime::from_timestamp_millis(e.at).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default(),
        truncate(&e.text, 2000),
    );
    if let Some(u) = &e.url {
        s.push_str(&format!("\n{u}"));
    }
    s.push_str("\n</event>");
    s
}

pub(super) fn follow_up(e: &EventRow) -> String {
    format!("Follow-up in your conversation (handle it, or hand it back with handback if it is outside this task):\n{}", card(e, true, &e.instance_id))
}

/// The first message of a task session
pub(super) fn brief(t: &TaskRow, events: &[EventRow], label: &dyn Fn(&str) -> String) -> String {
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
        s.push_str(&format!("\n## Request from the owner\n\n{r}\n"));
    }
    if t.is_connector() {
        s.push_str("\nThis task builds a Yi Console connector: follow \"Building a connector\" in your instructions, starting with connector_kit.\n");
    }
    if !events.is_empty() {
        s.push_str("\n## Events\n\n");
        for e in events {
            s.push_str(&card(e, true, &label(&e.instance_id)));
            s.push_str("\n\n");
        }
    }
    if let Some(w) = &t.worktree {
        s.push_str(&format!(
            "\nYou are in a git worktree of {} on branch {}. Commit your work there unless the delivery requirements in your instructions say otherwise.\n",
            t.workspace,
            w["branch"].as_str().unwrap_or("")
        ));
    }
    s.push_str("\nStart with ack, then do the work, and finish with report.");
    s
}

pub(super) fn task_uses_computer(t: &TaskRow) -> bool {
    t.spec["computerUse"].as_bool().unwrap_or(false)
}

pub(super) fn host_supports_computer_use(os: Option<&str>, arch: Option<&str>) -> Option<bool> {
    let (os, arch) = (os?, arch?);
    Some((os == "windows" && arch == "x86_64") || (os == "macos" && matches!(arch, "x86_64" | "aarch64")))
}

pub(super) fn task_view(t: &TaskRow) -> Value {
    json!({
        "taskId": t.id, "title": t.title, "mode": t.mode(), "state": t.state, "host": t.host, "sessionId": t.session_id,
        "cwd": t.cwd, "computerUse": task_uses_computer(t), "sop": t.spec.get("sop"), "sopName": t.spec.get("sopName"),
        "reviewCount": t.spec["reviewCount"].as_u64().unwrap_or(0),
        "priorSessions": t.spec.get("priorSessions"),
        "lastReport": t.last_report, "manual": t.manual, "createdAt": t.created_at,
    })
}

/// Normalize a memory `scope` argument: empty/null -> `""` (global), otherwise resolve against configured workspaces
/// to canonical `"<host>:<cwd>"` so typos and cross-host basename collisions never silently misfile memories.
pub(super) fn resolve_memory_scope(c: &BotConfig, v: &Value) -> Result<String> {
    if v.is_null() {
        return Ok(String::new());
    }
    if let Some(s) = v.as_str() {
        if s.trim().is_empty() {
            return Ok(String::new());
        }
    }
    if let Some(w) = c.find_workspace(v) {
        return Ok(BotConfig::workspace_key(&w.host, &w.cwd));
    }
    if c.workspaces.is_empty() {
        bail!("No workspaces are configured; omit `scope` or pass \"\" for a global memory.");
    }
    let avail: Vec<String> = c
        .workspaces
        .iter()
        .enumerate()
        .map(|(i, w)| {
            if w.name.is_empty() {
                format!("[{i}] {}:{}", w.host, w.cwd)
            } else {
                format!("[{i}] {} ({}:{})", w.name, w.host, w.cwd)
            }
        })
        .collect();
    bail!("Unknown memory scope {v}; pass \"\" for global, or one of the configured workspaces: {}.", avail.join(", "));
}

/// Rich phase-1 summary & owner decision context injected into phase-2 worktree sessions during an in-place upgrade
pub(super) fn phase1_handoff_text(t: &TaskRow) -> String {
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
        if let Some(opts) = r["options"].as_array().filter(|o| !o.is_empty()) {
            let lines: Vec<String> = opts.iter().filter_map(|v| v.as_str()).map(|o| format!("- {o}")).collect();
            if !lines.is_empty() {
                parts.push(format!("Options presented:\n{}", lines.join("\n")));
            }
        }
        if let Some(ans) = r["answered"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(format!("Owner's decision:\n{ans}"));
        }
    }
    if parts.is_empty() {
        "Phase 1 (read-only repo inspection) completed.".into()
    } else {
        parts.join("\n\n")
    }
}

/// Where connector_kit writes: `dir` as given when absolute, else relative to the task's directory
pub(super) fn kit_dir(cwd: &str, dir: Option<&str>) -> String {
    let cwd = cwd.trim_end_matches(['/', '\\']);
    let dir = dir.map(str::trim).filter(|d| !d.is_empty()).unwrap_or(crate::tools::DEFAULT_CONNECTOR_KIT_DIR);
    let dir = dir.trim_end_matches(['/', '\\']);
    if looks_like_path(dir) || dir.starts_with('\\') {
        dir.to_string()
    } else {
        format!("{cwd}/{}", dir.trim_start_matches("./").trim_start_matches(".\\"))
    }
}

pub(super) fn scratch_dir(bot_id: &str, task_id: &str) -> String {
    format!("~/.yi-console/bots/{bot_id}/tasks/{task_id}")
}

pub(super) fn looks_like_path(s: &str) -> bool {
    let s = s.trim();
    s.starts_with('/') || s.starts_with('~') || s.get(1..2) == Some(":")
}

pub(super) fn resolve_spawn_location(c: &BotConfig, a: &Value, restricted: bool) -> Result<(String, String, String)> {
    let requested_mode = match a["mode"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
        Some(m @ ("worktree" | "repo" | "scratch")) => Some(m),
        Some(other) => bail!("Unknown mode \"{other}\"; use worktree, repo, or scratch."),
        None if a["worktree"].as_bool() == Some(false) => Some("repo"),
        None => None,
    };
    let explicit_cwd = a["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let explicit_host = a["host"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let ws_arg = &a["workspace"];
    let has_ws_arg = !(ws_arg.is_null() || ws_arg.as_str().is_some_and(|s| s.trim().is_empty()));

    let matched_ws = if has_ws_arg { c.find_workspace(ws_arg) } else { None };
    let (ad_hoc_cwd, unmatched_ws) = if has_ws_arg && matched_ws.is_none() {
        if let Some(s) = ws_arg.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if !restricted && explicit_cwd.is_none() && looks_like_path(s) {
                (Some(s), None)
            } else {
                (explicit_cwd, Some(s.to_string()))
            }
        } else {
            (explicit_cwd, Some(ws_arg.to_string()))
        }
    } else {
        (explicit_cwd, None)
    };

    if let Some(bad) = unmatched_ws {
        if c.workspaces.is_empty() {
            bail!(
                "No workspaces are configured (cannot resolve \"{bad}\"); use mode=\"scratch\"{}.",
                if restricted { "" } else { " or pass `cwd`" }
            );
        }
        let avail: Vec<String> = c
            .workspaces
            .iter()
            .enumerate()
            .map(|(i, w)| if w.name.is_empty() { format!("[{i}] {}", w.cwd) } else { format!("[{i}] {} ({})", w.name, w.cwd) })
            .collect();
        bail!("Unknown workspace \"{bad}\"; configured workspaces: {}.", avail.join(", "));
    }

    if let Some(raw_cwd) = ad_hoc_cwd {
        if requested_mode == Some("scratch") {
            bail!("scratch mode does not take a workspace or cwd.");
        }
        let target_host = explicit_host.unwrap_or(&c.bot.host);
        let configured = c.workspaces.iter().any(|w| w.host == target_host && w.cwd == raw_cwd);
        if !configured && restricted {
            bail!(
                "Tasks triggered by events or routines may only use configured workspaces or scratch mode; \
                 ad-hoc directories (cwd) are only allowed when the owner asks directly in the Bot session."
            );
        }
        return Ok((
            requested_mode.unwrap_or("worktree").into(),
            target_host.into(),
            raw_cwd.into(),
        ));
    }

    if let Some(w) = matched_ws {
        if requested_mode == Some("scratch") {
            bail!("scratch mode does not take a workspace.");
        }
        return Ok((
            requested_mode.unwrap_or("worktree").into(),
            w.host.clone(),
            w.cwd.clone(),
        ));
    }

    if requested_mode == Some("scratch") {
        let host = match explicit_host {
            Some(h) => {
                if restricted && h != c.bot.host && !c.workspaces.iter().any(|w| w.host == h) {
                    bail!("Tasks triggered by events or routines may only run on configured hosts.");
                }
                h.to_string()
            }
            None => c.bot.host.clone(),
        };
        return Ok(("scratch".into(), host, String::new()));
    }
    if c.workspaces.len() == 1 {
        let w = &c.workspaces[0];
        return Ok((
            requested_mode.unwrap_or("worktree").into(),
            w.host.clone(),
            w.cwd.clone(),
        ));
    }
    if let Some(m) = requested_mode {
        if c.workspaces.is_empty() {
            bail!("No workspaces are configured for {m} mode; use mode=\"scratch\" or specify a directory.");
        } else {
            bail!("Multiple workspaces are configured; specify `workspace` (name or index) for {m} mode.");
        }
    }
    let host = match explicit_host {
        Some(h) => {
            if restricted && h != c.bot.host && !c.workspaces.iter().any(|w| w.host == h) {
                bail!("Tasks triggered by events or routines may only run on configured hosts.");
            }
            h.to_string()
        }
        None => c.bot.host.clone(),
    };
    Ok(("scratch".into(), host, String::new()))
}

/// Minimum trust level among waking items in a delivered batch (or External if empty)
pub(super) fn batch_trust_of(items: &[Inbox]) -> TurnTrust {
    items.iter().filter(|i| i.wake).map(|i| i.trust).min().unwrap_or(TurnTrust::External)
}

/// Whether the items waiting in an inbox are all the owner's own words
#[cfg(test)]
pub(super) fn items_are_owner(items: &[Inbox]) -> bool {
    !items.is_empty() && items.iter().filter(|i| i.wake).all(|i| i.owner)
}

/// A name for a new Bot until it picks one: the start of its role
pub(super) fn default_name(role: &str) -> String {
    let first = role.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("Bot");
    let name: String = first.chars().take(16).collect();
    let name = name
        .trim_end_matches(|c: char| {
            c.is_ascii_punctuation()
                || matches!(c, '\u{FF0C}' | '\u{3002}' | '\u{FF1B}' | '\u{FF1A}' | '\u{FF01}' | '\u{FF1F}' | '\u{3001}')
        })
        .to_string();
    if first.chars().count() > 16 { format!("{name}…") } else { name }
}

/// JSON merge patch (RFC 7386, except that null sets null rather than removing): objects merge, everything else replaces
pub(super) fn merge_patch(target: &mut Value, patch: &Value) {
    match (target.as_object_mut(), patch.as_object()) {
        (Some(t), Some(p)) => {
            for (k, v) in p {
                match t.get_mut(k) {
                    Some(old) if old.is_object() && v.is_object() => merge_patch(old, v),
                    _ => {
                        t.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        _ => *target = patch.clone(),
    }
}

/// What in a configuration change needs the owner's confirmation: acting on its own, who may ask, permission modes
pub(super) fn sensitive_changes(old: &BotConfig, new: &BotConfig) -> Vec<String> {
    let mut items = vec![];
    if new.accept != old.accept && new.accept == Accept::Auto {
        items.push("accept".to_string());
    }
    if new.allow != old.allow {
        items.push("allow".to_string());
    }
    if new.bot.permission_mode != old.bot.permission_mode || new.task.permission_mode != old.task.permission_mode {
        items.push("permission".to_string());
    }
    if (old.approval.reply && !new.approval.reply) || (old.approval.write && !new.approval.write) {
        items.push("approval".to_string());
    }
    if !old.task.computer_use && new.task.computer_use {
        items.push("computerUse".to_string());
    }
    items
}

/// Whether the Bot takes connector events now
pub(super) fn in_active_hours(c: &BotConfig) -> bool {
    c.active_hours.as_ref().map_or(true, |h| h.contains(chrono::Local::now().naive_local()))
}

/// Tokens a session used that count toward the daily reminder: input, output and cache writes (cache reads are
/// cheap and would swamp the number)
pub(super) fn session_tokens(usage: &Value) -> u64 {
    ["inputTokens", "outputTokens", "cacheWriteTokens"].iter().map(|k| usage[*k].as_u64().unwrap_or(0)).sum()
}

pub(super) fn fmt_tokens(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.0}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

/// Connector instances a Bot uses: its triggers, notify targets and allow list
pub(super) fn bot_instances(c: &BotConfig) -> Vec<String> {
    let mut v: Vec<String> = c.triggers.iter().chain(c.notify.iter()).cloned().chain(c.allow.iter().map(|a| a.instance.clone())).collect();
    v.sort();
    v.dedup();
    v
}

/// Settings marked x-secret in a connector's configuration schema
pub(super) fn secret_keys(schema: &Value) -> Vec<String> {
    schema["properties"].as_object().into_iter().flatten().filter(|(_, p)| p["x-secret"] == true).map(|(k, _)| k.clone()).collect()
}

/// For the Bot: new connector configurations that wait for the owner's secrets
pub(super) fn secrets_note(pending: &[Value]) -> String {
    if pending.is_empty() {
        return String::new();
    }
    let names: Vec<String> = pending
        .iter()
        .map(|p| {
            let missing = p["missing"].as_array().map(|m| m.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
            format!("{} (needs {missing})", p["name"].as_str().unwrap_or(""))
        })
        .collect();
    format!(
        "\nThese new connector configurations stay disabled until the owner enters their secrets in the card the app shows \
         in this session (you never see the values; you get a message when they are saved): {}. Tell the owner in one \
         sentence to fill in the card; never ask for the secret in the chat.",
        names.join("; ")
    )
}

/// Start of the local day `days_ago` days back, in ms
pub(super) fn local_midnight(days_ago: i64) -> i64 {
    let day = chrono::Local::now().date_naive() - chrono::Duration::days(days_ago);
    let midnight = day.and_hms_opt(0, 0, 0).unwrap();
    chrono::TimeZone::from_local_datetime(&chrono::Local, &midnight).earliest().map(|d| d.timestamp_millis()).unwrap_or(0)
}

pub(super) fn local_day(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default()
}

/// Per-day counts of events (by disposition) and tasks (by state) over the last `days` days, oldest first,
/// plus today's use of the task budget
pub(super) fn stats(store: &Store, bot_id: &str, tasks_per_day: u32, days: i64) -> Result<Value> {
    let (events, tasks) = store.activity_since(bot_id, local_midnight(days - 1))?;
    let mut out: Vec<(String, serde_json::Map<String, Value>, serde_json::Map<String, Value>)> =
        (0..days).rev().map(|i| (local_day(local_midnight(i)), Default::default(), Default::default())).collect();
    let bump = |m: &mut serde_json::Map<String, Value>, k: &str| {
        let n = m.get(k).and_then(Value::as_u64).unwrap_or(0);
        m.insert(k.to_string(), json!(n + 1));
    };
    let mut task_states = serde_json::Map::new();
    let mut disps = serde_json::Map::new();
    for (at, d) in &events {
        if let Some(day) = out.iter_mut().find(|x| x.0 == local_day(*at)) {
            bump(&mut day.1, d);
        }
        bump(&mut disps, d);
    }
    for (at, st) in &tasks {
        if let Some(day) = out.iter_mut().find(|x| x.0 == local_day(*at)) {
            bump(&mut day.2, st);
        }
        bump(&mut task_states, st);
    }
    let today = local_midnight(0);
    Ok(json!({
        "tasksPerDay": tasks_per_day,
        "tasksToday": tasks.iter().filter(|(at, _)| *at >= today).count(),
        "events": disps,
        "tasks": task_states,
        "days": out.into_iter().map(|(day, e, t)| json!({"day": day, "events": e, "tasks": t})).collect::<Vec<_>>(),
    }))
}
