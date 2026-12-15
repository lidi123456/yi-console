//! Proactive hard read-only Look Around inspection & Up Next suggestion queue.
//!
//! Disabled by default per Bot (`BotConfig.look_around.enabled == false`).
//! Runs zero-token deterministic checks (idle needsYou/ready tasks, unanswered addressed events,
//! uncommitted workspace changes) plus an optional hard read-only Bot turn where every mutating
//! `yi_bot` and `yi_mcp` tool is denied in code. Suggestions surface quietly in the Up Next drawer.

use super::helpers::{now_ms, short_id, truncate};
use super::{Engine, Inbox, TurnTrust};
use crate::config::BotConfig;
use crate::store::{EventDisposition, SuggestionRow, TaskState};
use anyhow::{anyhow, bail, Result};
use chrono::{Datelike, Local, Timelike};
use serde_json::{json, Value};
use std::sync::Arc;

const SUGGESTION_TTL_MS: i64 = 3 * 86_400_000;
const LOOK_AROUND_COOLDOWN_MS: i64 = 90 * 60_000;
const LOOK_AROUND_MAX_FAILURES: u32 = 10;

/// RAII guard that always clears `bot_id` from `Engine::look_around_running` on return, cancellation, or panic.
struct LookAroundGuard {
    engine: Arc<Engine>,
    bot_id: String,
}

impl Drop for LookAroundGuard {
    fn drop(&mut self) {
        self.engine.look_around_running.lock().unwrap().remove(&self.bot_id);
    }
}

/// Strict read-only allow-list of `yi_bot` actions permitted during a Look Around turn.
pub fn is_look_around_allowed_action(action: &str) -> bool {
    matches!(
        action,
        "list_tasks"
            | "task_status"
            | "read_event"
            | "read_thread"
            | "list_connectors"
            | "get_config"
            | "memory_list"
            | "notes_read"
            | "sop_get"
            | "list_host_info"
            | "list_tools"
            | "list_agents"
            | "suggest"
    )
}

pub fn in_look_around_slot(schedule: &str) -> bool {
    let now = Local::now();
    let wd = now.weekday().number_from_monday(); // 1=Mon..7=Sun
    let h = now.hour();
    let m = now.minute();
    if m > 15 {
        return false;
    }
    match schedule {
        "weekdays-2h" => wd <= 5 && matches!(h, 9 | 11 | 13 | 15 | 17 | 19),
        "mornings" => wd <= 5 && h == 9,
        "daily" => matches!(h, 9 | 17),
        _ => wd <= 5 && matches!(h, 9 | 13 | 17), // weekdays-4h default
    }
}

fn normalize_dedupe_key(source: &str, key_or_title: &str) -> String {
    let clean: String = key_or_title
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&c) { c } else { '-' })
        .collect();
    let compact = clean.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    format!("{}:{}", source.to_ascii_lowercase(), truncate(&compact, 80))
}

impl Engine {
    fn la_kv_ns(bot_id: &str) -> String {
        format!("bot:{bot_id}")
    }

    pub(super) fn is_look_around_turn(&self, bot_id: &str) -> bool {
        self.bots
            .lock()
            .unwrap()
            .get(bot_id)
            .is_some_and(|rt| rt.turn_look_around)
    }

    pub(super) fn spawn_scheduled_look_around(&self, c: BotConfig) {
        if !c.look_around.enabled || !in_look_around_slot(&c.look_around.schedule) {
            return;
        }
        let ns = Self::la_kv_ns(&c.id);
        let last_run: i64 = self
            .store
            .kv_get(&ns, "look_around_last_run_at")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if now_ms() - last_run < LOOK_AROUND_COOLDOWN_MS {
            return;
        }
        let bot_id = c.id.clone();
        if !self.look_around_running.lock().unwrap().insert(bot_id.clone()) {
            return;
        }
        let me = self.arc();
        let guard = LookAroundGuard {
            engine: me.clone(),
            bot_id: bot_id.clone(),
        };
        tokio::spawn(async move {
            let _guard = guard;
            let _ = me.run_look_around_inner(&bot_id, false).await;
        });
    }

    /// Execute a hard read-only Look Around pass:
    /// 1) Fast deterministic local inspection (idle tasks, unanswered addressed events, dirty git workspaces).
    /// 2) Optional read-only Bot turn when `focus` is set and the Bot session is idle.
    pub(super) async fn run_look_around(&self, bot_id: &str, manual: bool) -> Result<Value> {
        if !self.look_around_running.lock().unwrap().insert(bot_id.to_string()) {
            let open = self.store.open_suggestions(Some(bot_id), now_ms())?;
            return Ok(json!({ "ok": true, "alreadyRunning": true, "created": 0, "openCount": open.len(), "suggestions": open }));
        }
        let _guard = LookAroundGuard {
            engine: self.arc(),
            bot_id: bot_id.to_string(),
        };
        self.run_look_around_inner(bot_id, manual).await
    }

    async fn run_look_around_inner(&self, bot_id: &str, manual: bool) -> Result<Value> {
        let row = self.store.bot(bot_id)?;
        let c = &row.config;
        let now = now_ms();
        let ns = Self::la_kv_ns(bot_id);
        let mut created = 0u32;

        let res: Result<()> = async {
            // 1. Tasks waiting on owner (`needsYou` or `ready`) for > 1 hour (or immediately on manual scan)
            let idle_threshold = if manual { 0 } else { 3_600_000 };
            for t in self.store.tasks(Some(bot_id), 50)? {
                let last_activity = t
                    .last_report
                    .as_ref()
                    .and_then(|r| r["at"].as_i64())
                    .or(t.ended_at)
                    .or(t.started_at)
                    .unwrap_or(t.created_at);
                if matches!(t.state, TaskState::NeedsYou | TaskState::Ready)
                    && now - last_activity >= idle_threshold
                {
                    let question = t
                        .last_report
                        .as_ref()
                        .and_then(|r| r["question"].as_str().or_else(|| r["summary"].as_str()))
                        .unwrap_or("");
                    let title = if t.state == TaskState::NeedsYou {
                        format!("Task \"{}\" is waiting for your decision", truncate(&t.title, 70))
                    } else {
                        format!("Task \"{}\" is ready for review", truncate(&t.title, 70))
                    };
                    let why = if !question.trim().is_empty() {
                        truncate(question.trim(), 160)
                    } else {
                        format!("Task {} has been in {} state without closure.", t.id, t.state)
                    };
                    let draft = format!(
                        "Review task \"{}\" ({}) and summarize what you need from me or the final diff so we can close it.",
                        t.title, t.id
                    );
                    let sug = SuggestionRow {
                        id: short_id("sug"),
                        bot_id: bot_id.into(),
                        dedupe_key: normalize_dedupe_key("task", &t.id),
                        source: "task".into(),
                        title,
                        why,
                        draft_prompt: draft,
                        link: Some(format!("task:{}", t.id)),
                        status: "open".into(),
                        created_at: now,
                        updated_at: now,
                        expires_at: now + SUGGESTION_TTL_MS,
                    };
                    if self.store.upsert_suggestion(&sug, now)?.is_some() {
                        created += 1;
                    }
                }
            }

            // 2. Recent addressed / recorded external messages in the last 24h without a bound task
            let day_ago = now - 86_400_000;
            for ev in self.store.events(bot_id, None, 60, None)? {
                if ev.at < day_ago || ev.task_id.is_some() {
                    continue;
                }
                if ev.addressed && matches!(ev.disposition, EventDisposition::Recorded | EventDisposition::Observed) {
                    let who = if ev.sender_name.is_empty() { &ev.sender } else { &ev.sender_name };
                    let place = if ev.channel_name.is_empty() { &ev.channel_type } else { &ev.channel_name };
                    let src = if ev.connector_id.to_ascii_lowercase().contains("feishu") {
                        "feishu"
                    } else {
                        "connector"
                    };
                    let title = format!("Unanswered mention from {who} in {place}");
                    let why = truncate(&ev.text, 150);
                    let draft = format!(
                        "Inspect event {} from {} in {}, investigate what they asked, and draft a concise reply for my approval before sending.",
                        ev.id, who, place
                    );
                    let sug = SuggestionRow {
                        id: short_id("sug"),
                        bot_id: bot_id.into(),
                        dedupe_key: normalize_dedupe_key(src, &ev.id),
                        source: src.into(),
                        title,
                        why,
                        draft_prompt: draft,
                        link: ev.url.clone(),
                        status: "open".into(),
                        created_at: now,
                        updated_at: now,
                        expires_at: now + SUGGESTION_TTL_MS,
                    };
                    if self.store.upsert_suggestion(&sug, now)?.is_some() {
                        created += 1;
                    }
                }
            }

            // 3. Configured local workspaces with uncommitted changes (`git.changes` with `diff: false` + 10s timeout).
            // Filter to local non-empty workspaces BEFORE `.take(5)` so remote entries never crowd out local repos.
            // Isolate per-workspace failures (e.g. non-git folders or transient timeouts) so one workspace
            // never aborts remaining workspaces or Step 4 focus scans.
            for ws in c
                .workspaces
                .iter()
                .filter(|ws| !ws.cwd.trim().is_empty() && (ws.host.is_empty() || ws.host == "local"))
                .take(5)
            {
                let ch = match tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    self.rpc("git.changes", json!({ "cwd": ws.cwd, "diff": false })),
                )
                .await
                {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => {
                        let lower = format!("{e:#}").to_ascii_lowercase();
                        if !lower.contains("not a git repository") {
                            eprintln!("[look-around {bot_id}] git.changes skipped for {}: {e:#}", ws.cwd);
                        }
                        continue;
                    }
                    Err(_) => {
                        eprintln!("[look-around {bot_id}] git.changes timed out after 10s for {}", ws.cwd);
                        continue;
                    }
                };
                let count = ch["files"].as_array().map(|a| a.len()).unwrap_or(0);
                if count > 0 {
                    let label = if ws.name.is_empty() { &ws.cwd } else { &ws.name };
                    let branch = ch["branch"].as_str().unwrap_or("");
                    let title = if branch.is_empty() {
                        format!("Workspace {label} has {count} uncommitted file(s)")
                    } else {
                        format!("Workspace {label} ({branch}) has {count} uncommitted file(s)")
                    };
                    let why = "Uncommitted local work waiting for review, commit, or PR.".to_string();
                    let draft = format!(
                        "Spawn a read-only check on workspace \"{label}\" to summarize the {count} changed file(s) and suggest whether they are ready to commit or open a PR."
                    );
                    let sug = SuggestionRow {
                        id: short_id("sug"),
                        bot_id: bot_id.into(),
                        dedupe_key: normalize_dedupe_key("git", &format!("{}:{}", ws.cwd, branch)),
                        source: "git".into(),
                        title,
                        why,
                        draft_prompt: draft,
                        link: Some(ws.cwd.clone()),
                        status: "open".into(),
                        created_at: now,
                        updated_at: now,
                        expires_at: now + SUGGESTION_TTL_MS,
                    };
                    if self.store.upsert_suggestion(&sug, now)?.is_some() {
                        created += 1;
                    }
                }
            }

            // 4. If user configured a custom `focus` prompt and Bot is idle, enqueue a hard read-only scan turn
            let focus = c.look_around.focus.trim();
            let is_idle = {
                let bots = self.bots.lock().unwrap();
                bots.get(bot_id)
                    .map(|rt| {
                        !rt.sending
                            && !rt.starting
                            && matches!(rt.status.as_deref(), None | Some("idle" | "exited" | "error"))
                    })
                    .unwrap_or(true)
            };
            if !focus.is_empty() && is_idle && row.session.is_some() {
                let prompt = format!(
                    "<look-around readonly=\"true\">\n[YiConsole: Read-only Look Around scan. Mutating tools are hard-blocked. Inspect only what matches the owner's focus below, call `suggest(title, why, draft_prompt, source)` for up to 3 genuinely actionable items, and do NOT reply to external users or change any state.]\nFocus: {}\n</look-around>",
                    truncate(focus, 400)
                );
                let mut item = Inbox::note(prompt, true, TurnTrust::Review);
                item.look_around = true;
                self.push_item(bot_id, item);
            }

            Ok(())
        }
        .await;

        let _ = self.store.kv_set(&ns, "look_around_last_run_at", Some(&now.to_string()));
        match res {
            Ok(()) => {
                let _ = self.store.kv_set(&ns, "look_around_failures", Some("0"));
                self.changed();
                let open = self.store.open_suggestions(Some(bot_id), now)?;
                Ok(json!({ "ok": true, "created": created, "openCount": open.len(), "suggestions": open }))
            }
            Err(e) => {
                if created > 0 {
                    self.changed();
                }
                let prev_f: u32 = self
                    .store
                    .kv_get(&ns, "look_around_failures")
                    .ok()
                    .flatten()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let next_f = prev_f + 1;
                let _ = self.store.kv_set(&ns, "look_around_failures", Some(&next_f.to_string()));
                if next_f >= LOOK_AROUND_MAX_FAILURES && c.look_around.enabled {
                    if self
                        .save_mut_with(bot_id, "look-around-auto-pause", false, |latest| {
                            latest.look_around.enabled = false;
                            Ok(())
                        })
                        .await
                        .is_ok()
                    {
                        let _ = self.store.kv_set(&ns, "look_around_failures", Some("0"));
                        self.attention(
                            bot_id,
                            None,
                            "Look Around paused after 10 consecutive failures.",
                            "normal",
                        );
                    }
                }
                Err(e)
            }
        }
    }

    pub(super) fn bot_suggest(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        if self.turn_trust(&c.id) < TurnTrust::Review {
            bail!("`suggest` is only permitted in Owner or Look Around/Review turns.");
        }
        let title = a["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Missing required `title`"))?;
        let why = a["why"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Missing required `why`"))?;
        let draft = a["draft_prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Missing required `draft_prompt`"))?;
        if crate::memory_files::looks_like_secret(title)
            || crate::memory_files::looks_like_secret(why)
            || crate::memory_files::looks_like_secret(draft)
        {
            bail!("Refused suggestion containing secret-like data.");
        }
        let source = a["source"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("system");
        let link = a["link"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !crate::memory_files::looks_like_secret(s))
            .map(|s| truncate(s, 240));
        let dedupe_raw = a["dedupe_key"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(title);
        let now = now_ms();
        let row = SuggestionRow {
            id: short_id("sug"),
            bot_id: c.id.clone(),
            dedupe_key: normalize_dedupe_key(source, dedupe_raw),
            source: truncate(source, 32),
            title: truncate(title, 140),
            why: truncate(why, 240),
            draft_prompt: truncate(draft, 800),
            link,
            status: "open".into(),
            created_at: now,
            updated_at: now,
            expires_at: now + SUGGESTION_TTL_MS,
        };
        match self.store.upsert_suggestion(&row, now)? {
            Some(saved) => {
                self.changed();
                Ok(json!({ "suggested": true, "id": saved.id }))
            }
            None => Ok(json!({
                "suggested": false,
                "suppressed": true,
                "note": "Suggestion suppressed (dismissed within the last 30 days or started within the last 24 hours)."
            })),
        }
    }

    pub(super) fn cmd_bots_suggestions(&self, bot_id: Option<&str>) -> Result<Value> {
        let now = now_ms();
        let list = self.store.open_suggestions(bot_id, now)?;
        let look_around = if let Some(bid) = bot_id {
            let row = self.store.bot(bid)?;
            let ns = Self::la_kv_ns(bid);
            let last_run_at = self
                .store
                .kv_get(&ns, "look_around_last_run_at")
                .ok()
                .flatten()
                .and_then(|s| s.parse::<i64>().ok());
            let failures: u32 = self
                .store
                .kv_get(&ns, "look_around_failures")
                .ok()
                .flatten()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            json!({
                "enabled": row.config.look_around.enabled,
                "schedule": row.config.look_around.schedule,
                "focus": row.config.look_around.focus,
                "lastRunAt": last_run_at,
                "failures": failures,
            })
        } else {
            Value::Null
        };
        Ok(json!({ "suggestions": list, "lookAround": look_around }))
    }

    pub(super) fn cmd_bots_suggestion_action(&self, id: &str, action: &str) -> Result<Value> {
        let next = match action {
            "start" => "started",
            "dismiss" => "dismissed",
            other => bail!("Invalid suggestion action `{other}`; expected start or dismiss"),
        };
        let Some(row) = self.store.set_suggestion_status(id, next, now_ms())? else {
            bail!("Suggestion not found: {id}");
        };
        self.changed();
        Ok(json!({ "ok": true, "suggestion": row }))
    }
}
