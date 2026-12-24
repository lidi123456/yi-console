//! Control-plane RPC handler for daemon-hosted Bots, Tasks, Unified Interactions,
//! Built-in Instances, and External YCP v1 Connectors.
//!
//! Invoked directly by `yi-agentd`'s `server.rs` for all `yi_proto::methods::is_bot_rpc` calls.

use super::helpers::{
    attr, default_name, is_session_not_found, local_day, local_midnight, merge_redacted_config, now_ms,
    redact_connector_config, short_id, stats, truncate, REDACTED_SECRET,
};
use super::{Engine, SendPhase, TurnTrust, GATEWAY_KV_NS};
use crate::builtin;
use crate::config::{BotConfig, SessionSpec, TaskDefaults};
use crate::store::{
    BuiltinInstance, ConnectorBindingRow, EventDisposition, ExternalConnectorRow, InteractionState, TaskRow, TaskState,
};
use crate::ycp;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::{error_codes, methods, AppError};

const DEFAULT_SCOPES: &[&str] = &[
    "inbox:write",
    "outbox:write",
    "mcp:expose",
    "interactions:resolve",
    "resources:read",
];

/// Whether a pending interaction belongs to today's inbound-event funnel ("Pending" / `autoDone` math).
/// Excludes `task_ready` (post-task owner reviews, potentially cross-day or owner-initiated) and
/// `claim_owner` (identity bootstrap rather than a routed reply/action awaiting approval).
fn is_funnel_pending_interaction(i: &crate::store::InteractionRow) -> bool {
    i.kind != "task_ready" && i.kind != "claim_owner"
}

fn validate_connector_id(id: &str) -> Result<()> {
    let valid_chars = !id.is_empty()
        && id.len() <= 40
        && id
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    let reserved = matches!(
        id,
        "app" | "schedule" | "cron" | "system-events" | "session-events" | "app-channel" | "gateway" | "system"
    );
    if !valid_chars || reserved {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "connector.invalidId",
            format!(
                "Invalid or reserved connector id `{id}` (expected 1..=40 chars matching ^[a-z0-9][a-z0-9_-]*$)"
            ),
        )
        .param("id", id)
        .into());
    }
    Ok(())
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn req_str<'a>(a: &'a Value, key: &str) -> Result<&'a str> {
    a[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                format!("Missing required parameter `{key}`"),
            )
            .param("param", key)
            .into()
        })
}

fn opt_str<'a>(a: &'a Value, key: &str) -> Option<&'a str> {
    a[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn default_tool(info: &crate::backend::HostInfo, allowed: &[String]) -> String {
    for a in &info.agents {
        if a["enabled"].as_bool().unwrap_or(true)
            && a["available"].as_bool().unwrap_or(false)
            && a["capabilities"]["mcp"].as_bool().unwrap_or(false)
        {
            if let Some(id) = a["id"].as_str() {
                if crate::config::is_valid_bot_agent_for(id, Some(allowed)) {
                    return id.to_string();
                }
            }
        }
    }
    for v in &info.tools {
        if let Some(s) = v.as_str() {
            if crate::config::is_valid_bot_agent_for(s, Some(allowed)) {
                return s.to_string();
            }
        } else if v["installed"].as_bool().unwrap_or(true) && v["available"].as_bool().unwrap_or(true) {
            if let Some(s) = v["kind"].as_str().or_else(|| v["tool"].as_str()).or_else(|| v["name"].as_str()) {
                if crate::config::is_valid_bot_agent_for(s, Some(allowed)) {
                    return s.to_string();
                }
            }
        }
    }
    allowed.first().cloned().unwrap_or_else(|| "claude".into())
}

impl Engine {
    pub async fn command(&self, cmd: &str, a: Value) -> Result<Value> {
        match cmd {
            // ---------- Bots ----------
            methods::BOTS_LIST => self.cmd_bots_list(),
            methods::BOTS_GET => self.cmd_bots_get(req_str(&a, "id")?),
            methods::BOTS_DEFAULTS => {
                let info = self.backend.host_info();
                let supported = self.backend.mcp_supported_agents();
                let tool = default_tool(&info, &supported);
                let cfg = BotConfig {
                    id: String::new(),
                    name: String::new(),
                    avatar: None,
                    enabled: true,
                    dry_run: false,
                    workspaces: vec![],
                    bot: SessionSpec {
                        host: "local".into(),
                        cwd: String::new(),
                        tool: tool.clone(),
                        model: None,
                        effort: None,
                        permission_mode: Some(opt_str(&a, "permissionMode").unwrap_or("default").into()),
                        account_id: None,
                    },
                    task: TaskDefaults {
                        tool,
                        ..Default::default()
                    },
                    triggers: vec![],
                    notify: vec!["app".into()],
                    rules: vec![],
                    policy: Default::default(),
                    owners: vec![],
                    budget: Default::default(),
                    routines: vec![],
                    active_hours: None,
                    prompt: Default::default(),
                    sops: vec![],
                    prompt_revision: 0,
                    compact_at: 70,
                    tidy_up: Default::default(),
                    look_around: Default::default(),
                };
                Ok(json!({
                    "config": cfg,
                    "host": info,
                    "aiAgents": supported,
                    "aiTools": supported,
                }))
            }
            methods::BOTS_PREVIEW => {
                let mut c = super::helpers::parse_bot_config(&a["config"])?;
                c.normalize();
                let bot_p = self.bot_prompt(&c);
                let task_p = crate::prompt::task_prompt(&c);
                let sops_l0 = crate::prompt::format_sops_for_bot(&c.sops);
                let connectors_l0 = crate::prompt::format_connectors_for_bot(&self.connector_summaries(&c));
                let guides = crate::guides::bot_guide_topics(&c, &self.connector_guides(&c));
                let task_guides = crate::guides::task_guide_topics();
                let stub_chars = bot_p.chars().count();
                let on_demand_chars: usize = guides.iter().map(|g| g.chars).sum::<usize>()
                    + task_guides.iter().map(|g| g.chars).sum::<usize>();
                let total = (stub_chars + on_demand_chars).max(1);
                let saved_pct = ((on_demand_chars as f64 / total as f64) * 100.0).round() as u32;
                Ok(json!({
                    "bot": bot_p,
                    "task": task_p,
                    "sopsL0": sops_l0,
                    "connectorsL0": connectors_l0,
                    "guides": guides,
                    "taskGuides": task_guides,
                    "stats": {
                        "botStubChars": stub_chars,
                        "onDemandChars": on_demand_chars,
                        "savedPercent": saved_pct,
                    },
                }))
            }
            methods::BOTS_CREATE => Box::pin(self.cmd_bots_create(a)).await,
            methods::BOTS_SAVE => {
                // Defer normalize/validate into save_bot_tx so persisted SopHistory protects SOP IDs.
                let c = super::helpers::parse_bot_config(&a["config"])?;
                let saved = Box::pin(self.save(c, "user")).await?;
                let session = self.store.bot(&saved.id).ok().and_then(|r| r.session);
                Ok(json!({ "config": saved, "session": session }))
            }
            methods::BOTS_SET_ENABLED => {
                let id = req_str(&a, "id")?;
                let enabled = a["enabled"].as_bool().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing `enabled`",
                    )
                    .param("param", "enabled")
                })?;
                let saved = Box::pin(self.save_mut_with(id, "user", enabled, |c| {
                    c.enabled = enabled;
                    Ok(())
                }))
                .await?;
                Ok(json!({ "config": saved }))
            }
            methods::BOTS_DELETE => {
                let id = req_str(&a, "id")?;
                let sessions = a["sessions"].as_bool().unwrap_or(true);
                let kept_worktrees = Box::pin(self.delete_bot(id, sessions)).await?;
                Ok(json!({ "deleted": true, "keptWorktrees": kept_worktrees }))
            }
            methods::BOTS_RESTART => {
                let id = req_str(&a, "id")?;
                let row = self.store.bot(id)?;
                if let Some(s) = row.session {
                    let _ = self.rpc("session.delete", json!({ "sessionId": s.session_id })).await;
                }
                self.store.set_bot_session(id, None)?;
                self.clear_sops_synced(id);
                self.clear_connectors_synced(id);
                {
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(id.into()).or_default();
                    rt.status = None;
                    rt.compacting = false;
                    rt.sending = false;
                    rt.send_phase = SendPhase::Idle;
                    rt.turn_trust = TurnTrust::Owner;
                    rt.turn_events.clear();
                    rt.turn_runs.clear();
                    rt.turn_workspaces.clear();
                    rt.turn_reviewing.clear();
                    rt.turn_rule_policy = None;
                    rt.turn_allowed_task_modes.clear();
                    rt.turn_connector_offers = 0;
                    rt.turn_look_around = false;
                    rt.offered_connectors.clear();
                    rt.soul_sha = None;
                    rt.soul_baseline = None;
                    rt.memory_sha = None;
                    rt.memory_baseline = None;
                    rt.connectors_sha = None;
                }
                let fresh = Box::pin(self.ensure_session(id)).await?;
                Ok(json!({ "session": fresh }))
            }
            methods::BOTS_SEND => {
                let id = opt_str(&a, "id").or_else(|| opt_str(&a, "botId")).ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing `id`",
                    )
                    .param("param", "id")
                })?;
                let sid = req_str(&a, "sessionId")?;
                let text = a["text"].as_str().unwrap_or("").to_string();
                let images = a.get("images").cloned().unwrap_or(Value::Null);
                let read_sessions = a.get("readSessions").cloned().unwrap_or(Value::Null);
                let queue = a["queue"].as_bool().unwrap_or(false);
                let delivery = opt_str(&a, "delivery").map(str::to_string);
                Box::pin(self.send_owner_message(id, sid, text, images, read_sessions, queue, delivery))
                    .await?;
                Ok(json!({ "ok": true }))
            }
            methods::BOTS_PROMPTS => {
                let id = req_str(&a, "id")?;
                Ok(json!({ "revisions": self.store.prompts(id)? }))
            }
            methods::BOTS_PROMPT_RESTORE => {
                let id = req_str(&a, "id")?;
                let rev = a["revision"].as_u64().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing `revision`",
                    )
                    .param("param", "revision")
                })? as u32;
                let revs = self.store.prompts(id)?;
                let target = revs
                    .into_iter()
                    .find(|r| r.revision == rev)
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.promptRevisionNotFound",
                            format!("Prompt revision {rev} not found"),
                        )
                        .param("revision", rev as u64)
                    })?;
                let saved = self
                    .save_mut_with(id, "user", true, |c| {
                        c.prompt = target.sections;
                        c.sops = target.sops;
                        Ok(())
                    })
                    .await?;
                Ok(json!({ "config": saved }))
            }
            methods::BOTS_RUN_ROUTINE => {
                let id = opt_str(&a, "id").or_else(|| opt_str(&a, "botId")).ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing `id`",
                    )
                    .param("param", "id")
                })?;
                let rid = req_str(&a, "routineId")?;
                let bot = self.store.bot(id)?;
                let r = bot
                    .config
                    .routines
                    .iter()
                    .find(|x| x.id == rid)
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.routineNotFound",
                            format!("Routine not found: {rid}"),
                        )
                    })?;
                let run = self.start_routine(&bot.config, r, true)?;
                Ok(json!({ "run": run }))
            }
            methods::BOTS_ROUTINE_RUNS => {
                let id = opt_str(&a, "id").or_else(|| opt_str(&a, "botId")).ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing `id`",
                    )
                    .param("param", "id")
                })?;
                let rid = opt_str(&a, "routineId");
                let limit = a["limit"].as_u64().unwrap_or(30).clamp(1, 200) as usize;
                Ok(json!({ "runs": self.store.runs(id, rid, limit)? }))
            }
            methods::BOTS_EVENTS => {
                let id = req_str(&a, "id")?;
                let before = a["before"].as_i64();
                let limit = a["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
                let disp = opt_str(&a, "disposition")
                    .map(|s| s.parse::<EventDisposition>())
                    .transpose()?;
                Ok(json!({ "events": self.store.events(id, before, limit, disp)? }))
            }
            methods::BOTS_FUNNEL => {
                let id = req_str(&a, "id")?;
                let limit = a["limit"].as_u64().unwrap_or(40).clamp(1, 200) as usize;
                self.cmd_bots_funnel(id, limit)
            }
            methods::BOTS_STATS => {
                let id = req_str(&a, "id")?;
                let days = a["days"].as_i64().unwrap_or(14).clamp(1, 90);
                let bot = self.store.bot(id)?;
                let today = local_day(now_ms());
                let tok_today = self.tokens_on(id, &today);
                stats(&self.store, id, bot.config.budget.tasks_per_day, bot.config.budget.tokens_per_day, tok_today, days)
            }
            methods::BOTS_MEMORIES => {
                let id = req_str(&a, "id")?;
                let scope = a["scope"].as_str();
                Ok(json!({ "memories": self.store.memories(id, scope)? }))
            }
            methods::BOTS_SAVE_MEMORY => {
                let id = req_str(&a, "id")?;
                let mem_id = opt_str(&a, "memoryId");
                let scope = a["scope"].as_str().unwrap_or("");
                let content = req_str(&a, "content")?;
                let bot_opt = self.store.bot(id).ok();
                let saved = {
                    let lock = crate::memory_files::bot_memory_lock(id);
                    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    // Inspect prior row regardless of target scope so global->workspace moves clean MEMORY.md too.
                    let prev_global = mem_id.and_then(|mid| {
                        self.store.memories(id, None).ok().and_then(|rows| {
                            rows.into_iter()
                                .find(|r| r.id == mid && r.scope.is_empty())
                                .map(|r| r.content)
                        })
                    });
                    // Ensure MEMORY.md exists BEFORE saving to SQLite so first-time migration never double-inserts.
                    let existing_md = if scope.is_empty() || prev_global.is_some() {
                        if let Some(ref bot) = bot_opt {
                            let legacy = self.store.memories(id, None).unwrap_or_default();
                            crate::memory_files::ensure_bot_files_unlocked(
                                &self.backend.data_dir(),
                                &bot.config,
                                &legacy,
                            )
                            .ok()
                            .map(|(_, md)| md)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let saved = self.store.save_memory(id, mem_id, scope, content, "owner", now_ms())?;
                    if let (Some(ref bot), Some(mut md)) = (bot_opt.as_ref(), existing_md) {
                        let mut changed_md = false;
                        if let Some(old_text) = prev_global.as_deref() {
                            let (trimmed, removed) = crate::memory_files::remove_memory_exact(&md, old_text);
                            if !removed.is_empty() {
                                md = trimmed;
                                changed_md = true;
                            }
                        }
                        if scope.is_empty() {
                            // Deduplicate any pre-existing exact match so repeat saves never double-write MEMORY.md.
                            let (deduped, _) = crate::memory_files::remove_memory_exact(&md, content);
                            let bullet = crate::memory_files::format_memory_bullet(None, content, None);
                            md = crate::memory_files::prepend_memory_line(&deduped, &bullet);
                            changed_md = true;
                        }
                        if changed_md
                            && crate::memory_files::save_bot_file_unlocked(
                                &self.backend.data_dir(),
                                &bot.config,
                                "MEMORY.md",
                                &md,
                                "owner",
                                if scope.is_empty() {
                                    "Owner saved global memory"
                                } else {
                                    "Owner moved global memory to workspace scope"
                                },
                            )
                            .is_ok()
                        {
                            // Update in-memory baseline/SHA atomically while holding `bot_memory_lock`.
                            self.mark_memory_updated(id, &md);
                            self.bots.lock().unwrap().entry(id.into()).or_default().memory_sha = None;
                        }
                    }
                    saved
                };
                self.bots.lock().unwrap().entry(id.into()).or_default().memories_due = true;
                self.changed();
                Ok(json!({ "memory": saved }))
            }
            methods::BOTS_DELETE_MEMORY => {
                let id = req_str(&a, "id")?;
                let mem_id = req_str(&a, "memoryId")?;
                let bot_opt = self.store.bot(id).ok();
                let deleted = {
                    let lock = crate::memory_files::bot_memory_lock(id);
                    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let deleted_global = self
                        .store
                        .memories(id, Some(""))
                        .ok()
                        .and_then(|rows| rows.into_iter().find(|r| r.id == mem_id).map(|r| r.content));
                    let deleted = self.store.delete_memory(id, mem_id)?;
                    if deleted {
                        if let (Some(old_text), Some(ref bot)) = (deleted_global.as_deref(), bot_opt.as_ref()) {
                            let legacy = self.store.memories(id, None).unwrap_or_default();
                            if let Ok((_, md)) = crate::memory_files::ensure_bot_files_unlocked(
                                &self.backend.data_dir(),
                                &bot.config,
                                &legacy,
                            ) {
                                let (next, removed) = crate::memory_files::remove_memory_exact(&md, old_text);
                                if !removed.is_empty()
                                    && crate::memory_files::save_bot_file_unlocked(
                                        &self.backend.data_dir(),
                                        &bot.config,
                                        "MEMORY.md",
                                        &next,
                                        "owner",
                                        "Owner deleted global memory",
                                    )
                                    .is_ok()
                                {
                                    self.mark_memory_updated(id, &next);
                                    self.bots.lock().unwrap().entry(id.into()).or_default().memory_sha = None;
                                }
                            }
                        }
                    }
                    deleted
                };
                self.bots.lock().unwrap().entry(id.into()).or_default().memories_due = true;
                self.changed();
                Ok(json!({ "deleted": deleted }))
            }
            methods::BOTS_SAVE_NOTES => {
                let id = req_str(&a, "id")?;
                let notes = a["notes"].as_str().unwrap_or("");
                self.store.set_notes(id, notes)?;
                self.bots.lock().unwrap().entry(id.into()).or_default().notes_due = true;
                self.changed();
                Ok(json!({ "ok": true }))
            }
            methods::BOTS_RESOLVE_ATTENTION => {
                const MAX_RESOLVE_IDS: usize = 500;
                let now = now_ms();
                let resolved = if let Some(aid) = opt_str(&a, "id") {
                    self.store.resolve_attention(Some(aid), None, now)?
                } else if let Some(raw_ids) = a.get("ids").filter(|v| !v.is_null()) {
                    let Some(arr) = raw_ids.as_array() else {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "bots.attentionIdsMustBeArray",
                            "`ids` must be an array of attention IDs",
                        )
                        .into());
                    };
                    if arr.len() > MAX_RESOLVE_IDS {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "bots.attentionIdsTooMany",
                            format!("`ids` cannot exceed {MAX_RESOLVE_IDS} items"),
                        )
                        .param("max", MAX_RESOLVE_IDS as u64)
                        .into());
                    }
                    let mut seen = std::collections::HashSet::with_capacity(arr.len());
                    let mut list = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(s) = item.as_str() else {
                            return Err(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "bots.attentionIdElementInvalid",
                                "Each entry in `ids` must be a string",
                            )
                            .into());
                        };
                        let trimmed = s.trim();
                        if !trimmed.is_empty() && seen.insert(trimmed) {
                            list.push(trimmed.to_string());
                        }
                    }
                    if list.is_empty() {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "bots.attentionTargetRequired",
                            "Provide `id`, `ids`, `taskId`, or `botId` to resolve attention",
                        )
                        .into());
                    }
                    self.store.resolve_attention_ids(&list, now)?
                } else if let Some(tid) = opt_str(&a, "taskId") {
                    self.store.resolve_attention(None, Some(tid), now)?
                } else if let Some(bid) = opt_str(&a, "botId") {
                    self.store.resolve_bot_attention(bid, now)?
                } else {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.attentionTargetRequired",
                        "Provide `id`, `ids`, `taskId`, or `botId` to resolve attention",
                    )
                    .into());
                };
                if resolved > 0 {
                    self.changed();
                }
                Ok(json!({ "ok": true, "resolved": resolved }))
            }
            methods::BOTS_TEST_RULES => {
                let id = req_str(&a, "id")?;
                let bot = self.store.bot(id)?;
                self.run_test_rules(&bot.config, &a)
            }
            methods::BOTS_MEMORY_FILES => {
                let id = req_str(&a, "id")?;
                self.cmd_bots_memory_files(id)
            }
            methods::BOTS_SAVE_SOUL => {
                let id = req_str(&a, "id")?;
                let content = a["content"].as_str().unwrap_or("");
                self.cmd_bots_save_soul(id, content)
            }
            methods::BOTS_SAVE_MEMORY_FILE => {
                let id = req_str(&a, "id")?;
                let file = opt_str(&a, "file").unwrap_or("MEMORY.md");
                let content = a["content"].as_str().unwrap_or("");
                self.cmd_bots_save_memory_file(id, file, content)
            }
            methods::BOTS_MEMORY_UNDO => {
                let id = req_str(&a, "id")?;
                let undo_id = req_str(&a, "undoId")?;
                self.cmd_bots_memory_undo(id, undo_id)
            }
            methods::BOTS_MEMORY_TIDY_NOW => {
                let id = req_str(&a, "id")?;
                let outcome = self.execute_bot_tidy_up(id)?;
                Ok(serde_json::to_value(outcome)?)
            }
            methods::BOTS_SUGGESTIONS => {
                let id = opt_str(&a, "id");
                self.cmd_bots_suggestions(id)
            }
            methods::BOTS_SUGGESTION_ACTION => {
                let id = req_str(&a, "id")?;
                let action = req_str(&a, "action")?;
                self.cmd_bots_suggestion_action(id, action)
            }
            methods::BOTS_LOOK_AROUND_NOW => {
                let id = req_str(&a, "id")?;
                Box::pin(self.run_look_around(id, true)).await
            }
            methods::BOTS_ADOPT_SESSION => Box::pin(self.cmd_bots_adopt_session(a)).await,
            methods::BOTS_RELEASE_SESSION => Box::pin(self.cmd_bots_release_session(a)).await,

            // ---------- Tasks ----------
            methods::TASKS_LIST => {
                let bid = opt_str(&a, "botId");
                let limit = a["limit"].as_u64().unwrap_or(100).clamp(1, 500) as usize;
                Ok(json!({ "tasks": self.store.tasks(bid, limit)? }))
            }
            methods::TASKS_EVENTS => {
                let tid = req_str(&a, "id")?;
                let t = self.store.task(tid)?;
                let events: Vec<Value> = t
                    .event_ids
                    .iter()
                    .filter_map(|eid| self.store.event(eid).ok())
                    .filter_map(|e| serde_json::to_value(e).ok())
                    .collect();
                Ok(json!({ "events": events }))
            }
            methods::TASKS_STOP => {
                let tid = req_str(&a, "id")?;
                self.stop_task(tid, None).await?;
                Ok(json!({ "ok": true }))
            }
            methods::TASKS_MARK_DONE => {
                let tid = req_str(&a, "id")?;
                self.mark_task_done_inner(tid, None, "Marked done by owner", true, "owner (app)")
                    .await?;
                Ok(json!({ "ok": true }))
            }
            methods::TASKS_CONTINUE => {
                let tid = req_str(&a, "id")?;
                let text = a["text"].as_str().unwrap_or("").trim().to_string();
                let mut t = self.store.task(tid)?;
                if t.state == TaskState::Queued {
                    self.store.update_task(tid, |fresh| {
                        fresh.hold = false;
                        Ok(Some(()))
                    })?;
                    let state = self.try_start(tid).await?;
                    return Ok(json!({ "ok": true, "state": state }));
                }
                if t.manual {
                    self.store.update_task(tid, |fresh| {
                        fresh.manual = false;
                        Ok(Some(()))
                    })?;
                    t.manual = false;
                }
                let msg = if text.is_empty() {
                    "Continue where you left off.".to_string()
                } else {
                    text
                };
                self.resume_or_requeue_task(&mut t, msg).await?;
                self.changed();
                Ok(json!({ "ok": true }))
            }
            methods::TASKS_ANSWER => {
                let tid = req_str(&a, "id")?;
                let answer = req_str(&a, "answer")?;
                // Pass `settle_decisions = false` so `reopen_inner` does not prematurely supersede pending
                // `task_decision` rows before the explicit `"reply"` claim below (and preserves `Pending`
                // if `apply_task_answer` returns an error).
                self.apply_task_answer(tid, answer, false).await?;
                // Also mark any pending `task_decision` interactions for this task as resolved
                for inter in self.store.pending_interactions_for_task(tid, Some("task_decision"))? {
                    if let Ok(Some(claimed)) = self.store.claim_interaction(
                        &inter.id,
                        InteractionState::Resolved,
                        "reply",
                        None,
                        Some(answer),
                        None,
                        "owner (app)",
                        now_ms(),
                    ) {
                        self.sync_interaction_cards(&claimed, "Answered in App").await;
                        self.emit_interaction_card(&claimed);
                    }
                }
                self.changed();
                Ok(json!({ "ok": true }))
            }
            methods::TASKS_MANUAL => {
                let tid = req_str(&a, "id")?;
                let t = self.store.task(tid)?;
                self.store.update_task(tid, |fresh| {
                    fresh.manual = true;
                    Ok(Some(()))
                })?;
                self.push_trusted(
                    &t.bot_id,
                    format!(
                        "<owner event=\"task-manual\" task=\"{}\">Owner took over task \"{}\" manually. Do not intervene until handed back.</owner>",
                        t.id, t.title
                    ),
                    false,
                    TurnTrust::Owner,
                );
                self.changed();
                Ok(json!({ "ok": true }))
            }
            methods::TASKS_HAND_BACK => {
                let tid = req_str(&a, "id")?;
                let note = opt_str(&a, "note").unwrap_or("");
                let mut t = self.store.task(tid)?;
                self.store.update_task(tid, |fresh| {
                    fresh.manual = false;
                    Ok(Some(()))
                })?;
                t.manual = false;
                if !note.is_empty() {
                    let _ = self
                        .send_to_task(&mut t, format!("<owner event=\"hand-back\">{note}</owner>"))
                        .await;
                }
                self.push_trusted(
                    &t.bot_id,
                    format!(
                        "<owner event=\"task-handback\" task=\"{}\">Owner handed task \"{}\" back to the Bot. {}</owner>",
                        t.id,
                        t.title,
                        truncate(note, 200)
                    ),
                    true,
                    TurnTrust::Owner,
                );
                self.changed();
                Ok(json!({ "ok": true }))
            }
            methods::TASKS_RETRY => {
                let tid = req_str(&a, "id")?;
                let mut t = self.store.task(tid)?;
                self.resume_or_requeue_task(&mut t, "Please retry and report the outcome.".into())
                    .await?;
                self.changed();
                Ok(json!({ "ok": true }))
            }
            methods::TASKS_CLEANUP => {
                let tid = req_str(&a, "id")?;
                let bot_id = self.store.task(tid)?.bot_id;
                let _cleaning_guard = self.try_acquire_cleaning_bot(&bot_id)?;
                let outcome = self
                    .cleanup_single_ended_task(tid, None, None, false, false, "owner (app)")
                    .await?;
                if outcome.mutated {
                    self.changed();
                }
                if let Some(conflict) = outcome.record_delete_conflict {
                    return Err(conflict.into_app_error(&outcome.task_id).into());
                }
                if let Some(err) = outcome.error {
                    return Err(anyhow!(err));
                }
                Ok(json!({
                    "ok": true,
                    "worktreeRemoved": matches!(
                        outcome.worktree.status,
                        super::tasks::WorktreeCleanupStatus::Removed
                            | super::tasks::WorktreeCleanupStatus::AlreadyGone
                    ),
                    "worktreeKeptReason": outcome.worktree.reason,
                    "sessionsDeleted": outcome.sessions_deleted,
                    "sessionsUnbound": outcome.sessions_unbound,
                }))
            }
            methods::TASKS_CLEANUP_ENDED => {
                let bot_id = req_str(&a, "botId")?;
                let task_ids = super::tasks::parse_task_ids_param(&a, "taskIds")?;
                let include_failed = super::helpers::opt_bool(&a, "includeFailed", true)?;
                let recheck_kept_worktrees =
                    super::helpers::opt_bool(&a, "recheckKeptWorktrees", false)?;
                let delete_records = super::helpers::opt_bool(&a, "deleteRecords", false)?;
                let dry_run = super::helpers::opt_bool(&a, "dryRun", false)?;
                self.cleanup_ended_tasks_batch(
                    bot_id,
                    task_ids,
                    include_failed,
                    recheck_kept_worktrees,
                    delete_records,
                    dry_run,
                    "owner (app)",
                )
                .await
            }
            methods::TASKS_DELETE => {
                let tid = req_str(&a, "id")?;
                let bot_id = self.store.task(tid)?.bot_id;
                let _cleaning_guard = self.try_acquire_cleaning_bot(&bot_id)?;
                let outcome = self
                    .cleanup_single_ended_task(tid, None, None, true, false, "owner (app)")
                    .await?;
                if outcome.mutated {
                    self.changed();
                }
                if let Some(conflict) = outcome.record_delete_conflict {
                    return Err(conflict.into_app_error(&outcome.task_id).into());
                }
                if let Some(err) = outcome.error {
                    return Err(anyhow!(err));
                }
                let kept_reason = match outcome.worktree.status {
                    super::tasks::WorktreeCleanupStatus::KeptDirty => Some("dirty"),
                    super::tasks::WorktreeCleanupStatus::KeptUnmerged => Some("unmerged"),
                    super::tasks::WorktreeCleanupStatus::Error => Some("error"),
                    _ => None,
                };
                Ok(json!({
                    "ok": true,
                    "taskId": outcome.task_id,
                    "deleted": outcome.record_deleted,
                    "keptReason": kept_reason,
                    "worktreePath": outcome.worktree.path,
                    "worktreeBranch": outcome.worktree.branch,
                    "worktreeRemoved": matches!(
                        outcome.worktree.status,
                        super::tasks::WorktreeCleanupStatus::Removed
                            | super::tasks::WorktreeCleanupStatus::AlreadyGone
                    ),
                    "sessionsDeleted": outcome.sessions_deleted,
                    "sessionsUnbound": outcome.sessions_unbound,
                }))
            }
            methods::TASKS_REMOVE_WORKTREE => {
                let tid = req_str(&a, "id")?;
                let mut t = self.store.task(tid)?;
                let _cleaning_guard = self.try_acquire_cleaning_bot(&t.bot_id)?;
                if t.spec["adopted"].as_bool() == Some(true)
                    && !super::helpers::has_bot_created_worktree(&t)
                {
                    bail!("Adopted sessions own their own worktree; release the session instead of deleting its worktree.");
                }
                let res = self
                    .drop_worktree_safe(&mut t, false, false, false, None)
                    .await;
                let removed = matches!(
                    res.status,
                    super::tasks::WorktreeCleanupStatus::Removed
                        | super::tasks::WorktreeCleanupStatus::AlreadyGone
                );
                if removed || res.metadata_updated {
                    self.changed();
                }
                Ok(json!({ "removed": removed }))
            }

            // ---------- Unified Interactions ----------
            methods::INTERACTIONS_LIST => {
                let bid = opt_str(&a, "botId");
                let state = opt_str(&a, "state")
                    .map(|s| s.parse::<InteractionState>())
                    .transpose()?;
                let limit = a["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
                Ok(json!({ "interactions": self.store.interactions(bid, state, limit)? }))
            }
            methods::INTERACTIONS_RESOLVE => {
                let id = req_str(&a, "id")?;
                let decision = opt_str(&a, "decision").unwrap_or("allow_once");
                let option_id = opt_str(&a, "optionId");
                let edited_text = opt_str(&a, "editedText");
                let comment = opt_str(&a, "comment");
                let resolved = Box::pin(self.resolve_interaction(
                    id,
                    decision,
                    option_id,
                    edited_text,
                    comment,
                    "owner (app)",
                ))
                .await?;
                Ok(json!({ "interaction": resolved }))
            }

            // ---------- Connectors & YCP Gateway ----------
            methods::CONNECTORS_GATEWAY => Ok(serde_json::to_value(self.ycp.status())?),
            methods::CONNECTORS_SET_GATEWAY => {
                let port = a["port"]
                    .as_u64()
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p >= 1024)
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "connector.invalidGatewayPort",
                            "Gateway port must be between 1024 and 65535",
                        )
                    })?;
                self.store.kv_set(GATEWAY_KV_NS, "port", Some(&port.to_string()))?;
                let status = self.ycp.start_ws(self.arc(), port).await;
                self.changed();
                Ok(serde_json::to_value(status)?)
            }
            methods::CONNECTORS_LIST => Ok(self.connectors_overview_json()),
            methods::CONNECTORS_DISCOVER_LOCAL => {
                let extra = opt_str(&a, "dir").map(Path::new);
                let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), extra);
                Ok(json!({ "manifests": manifests }))
            }
            methods::CONNECTORS_CREATE => Box::pin(self.cmd_connectors_create(a)).await,
            methods::CONNECTORS_UPDATE => Box::pin(self.cmd_connectors_update(a)).await,
            methods::CONNECTORS_DELETE => {
                let id = req_str(&a, "id")?;
                // G3: Validate connector id and snapshot trusted row BEFORE deleting DB row & stopping process.
                validate_connector_id(id)?;
                let prev_row = self.store.external_connector(id).ok();
                // Delete DB row BEFORE stopping/kicking so a concurrent reconnect cannot re-register live.
                let _ = self.store.kv_set("_managed_tokens", id, None);
                let _ = self.store.kv_set(ycp::CONFIG_UPDATED_AT_KV_NS, id, None);
                self.store.delete_external_connector(id)?;
                self.invalidate_mcp_tools_cache(id);
                self.ycp.stop_managed(id);
                self.ycp.kick(id, "Connector deleted");
                if let Some(row) = prev_row {
                    if !row.command.is_empty() {
                        let _ = Box::pin(self.invoke_connector_revoke_uat(&row, None, 5)).await;
                    }
                    let data_dir = self.backend.data_dir();
                    super::media_guard::remove_dir_safe_under_data_dir(
                        &data_dir,
                        &["connector-secrets", "feishu-uat", id],
                    );
                    super::media_guard::remove_dir_safe_under_data_dir(
                        &data_dir,
                        &["connector-downloads", id],
                    );
                }
                self.changed();
                Ok(json!({ "deleted": true }))
            }
            methods::CONNECTORS_SET_ENABLED => {
                let id = req_str(&a, "id")?;
                let enabled = a["enabled"].as_bool().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing `enabled`",
                    )
                    .param("param", "enabled")
                })?;
                let mut row = self.store.external_connector(id)?;
                row.enabled = enabled;
                row.updated_at = now_ms();
                if enabled && row.mode == "managed" && self.store.kv_get("_managed_tokens", &row.id).ok().flatten().is_none() {
                    let (raw_token, token_hash, token_prefix) = ycp::generate_token(&row.id);
                    row.token_hash = token_hash;
                    row.token_prefix = token_prefix;
                    let _ = self.store.kv_set("_managed_tokens", &row.id, Some(&raw_token));
                }
                self.store.save_external_connector(&row)?;
                self.invalidate_mcp_tools_cache(id);
                if enabled {
                    if row.mode == "managed" && !row.command.is_empty() {
                        let raw_tok = self.store.kv_get("_managed_tokens", &row.id).ok().flatten();
                        self.ycp.start_managed(self.arc(), row.clone(), raw_tok);
                    }
                } else {
                    self.ycp.stop_managed(id);
                    self.ycp.kick(id, "Connector disabled");
                }
                self.changed();
                let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), None);
                Ok(json!({ "connector": self.redacted_connector(&row, &manifests) }))
            }
            methods::CONNECTORS_ROTATE_TOKEN => {
                let id = req_str(&a, "id")?;
                let mut row = self.store.external_connector(id)?;
                let (raw_token, token_hash, token_prefix) = ycp::generate_token(&row.id);
                row.token_hash = token_hash;
                row.token_prefix = token_prefix;
                row.updated_at = now_ms();
                self.store.save_external_connector(&row)?;
                if row.mode == "managed" {
                    let _ = self.store.kv_set("_managed_tokens", &row.id, Some(&raw_token));
                }
                self.ycp.kick(&row.id, "Connector token rotated");
                self.invalidate_mcp_tools_cache(&row.id);
                if row.enabled && row.mode == "managed" && !row.command.is_empty() {
                    self.ycp.start_managed(self.arc(), row.clone(), Some(raw_token.clone()));
                }
                self.changed();
                let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), None);
                Ok(json!({ "connector": self.redacted_connector(&row, &manifests), "token": raw_token }))
            }
            methods::CONNECTORS_SAVE_BINDINGS => {
                let cid = req_str(&a, "connectorId")?;
                let conn = self.store.external_connector(cid)?;
                let prev_bound: std::collections::HashSet<String> = self
                    .store
                    .bindings_for_connector(cid)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|b| b.enabled)
                    .map(|b| b.bot_id)
                    .collect();
                let raw_list = a["bindings"].as_array().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.missingBindingsArray",
                        "Missing `bindings` array",
                    )
                })?;
                let now = now_ms();
                let mut parsed = vec![];
                for item in raw_list {
                    let bot_id = item["botId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "connector.bindingMissingBotId",
                                "Each binding requires `botId`",
                            )
                        })?;
                    let _ = self.store.bot(bot_id)?;
                    let id = item["id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| short_id("bnd"));
                    let enabled = item["enabled"].as_bool().unwrap_or(true);
                    let scopes: Vec<String> = item["scopes"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_else(|| DEFAULT_SCOPES.iter().map(|s| (*s).to_string()).collect());
                    let meta = item.get("meta").cloned().unwrap_or_else(|| json!({}));
                    parsed.push(ConnectorBindingRow {
                        id,
                        connector_id: cid.into(),
                        bot_id: bot_id.into(),
                        enabled,
                        scopes,
                        meta,
                        created_at: now,
                    });
                }
                self.store.replace_connector_bindings(cid, &parsed)?;
                self.push_bindings_updated(cid);
                if conn.enabled {
                    for b in &parsed {
                        if b.enabled && !prev_bound.contains(&b.bot_id) {
                            self.notify_bot_connector_connected(&b.bot_id, &conn.id, &conn.name);
                        }
                    }
                }
                self.changed();
                Ok(json!({ "bindings": self.store.bindings_for_connector(cid)? }))
            }
            methods::CONNECTORS_START_MANAGED => {
                let id = req_str(&a, "id")?;
                let row = self.store.external_connector(id)?;
                if row.mode != "managed" {
                    bail!("Connector `{id}` is standalone, not managed.");
                }
                let raw_tok = self.store.kv_get("_managed_tokens", &row.id).ok().flatten();
                self.invalidate_mcp_tools_cache(&row.id);
                self.ycp.start_managed(self.arc(), row, raw_tok);
                self.changed();
                Ok(json!({ "started": true }))
            }
            methods::CONNECTORS_STOP_MANAGED => {
                let id = req_str(&a, "id")?;
                self.invalidate_mcp_tools_cache(id);
                self.ycp.stop_managed(id);
                self.changed();
                Ok(json!({ "stopped": true }))
            }
            methods::CONNECTORS_KICK => {
                let id = req_str(&a, "id")?;
                self.invalidate_mcp_tools_cache(id);
                let kicked = self.ycp.kick(id, "Disconnected by owner");
                self.changed();
                Ok(json!({ "kicked": kicked }))
            }
            methods::CONNECTORS_INSTANCES => Ok(json!({
                "specs": builtin::specs(),
                "instances": self.store.builtin_instances()?,
            })),
            methods::CONNECTORS_SAVE_INSTANCE => {
                let mut inst: BuiltinInstance = serde_json::from_value(a["instance"].clone())?;
                if inst.id.trim().is_empty() {
                    inst.id = short_id("bi");
                }
                if inst.name.trim().is_empty() {
                    inst.name = inst.connector_id.clone();
                }
                builtin::validate_builtin_config(&inst.connector_id, &inst.config)?;
                self.store.save_builtin_instance(&inst)?;
                if inst.enabled {
                    self.start_builtin_instance(&inst.id, &inst.connector_id, inst.config.clone())?;
                } else {
                    self.stop_builtin_instance(&inst.id);
                }
                self.changed();
                Ok(json!({ "instance": inst }))
            }
            methods::CONNECTORS_DELETE_INSTANCE => {
                let id = req_str(&a, "id")?;
                self.stop_builtin_instance(id);
                self.store.delete_builtin_instance(id)?;
                self.changed();
                Ok(json!({ "deleted": true }))
            }
            methods::CONNECTORS_OUTBOX => {
                let cid = opt_str(&a, "connectorId");
                let bid = opt_str(&a, "botId");
                let limit = a["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
                Ok(json!({ "items": self.store.outbox_list(cid, bid, limit)? }))
            }
            methods::CONNECTORS_RETRY_OUTBOX => {
                let id = req_str(&a, "id")?;
                let row = self.store.outbox_retry(id, now_ms())?;
                self.flush_connector_outbox(&row.connector_id).await;
                self.changed();
                Ok(json!({ "item": self.store.outbox_get(id).unwrap_or(row) }))
            }
            methods::CONNECTORS_TOOLS => {
                let cid = req_str(&a, "connectorId")?;
                let filter_srv = opt_str(&a, "server");
                let allow_stdio = self.connector_allow_stdio_mcp(cid);
                let declared: Vec<_> = self
                    .ycp
                    .live_of(cid)
                    .map(|l| l.mcp_servers_snapshot())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|srv| filter_srv.map(|f| srv.name == f).unwrap_or(true))
                    .collect();
                let fetched = futures_util::future::join_all(declared.into_iter().map(|srv| async move {
                    let res = self.list_mcp_tools_cached(cid, &srv, allow_stdio, true).await;
                    (srv, res)
                }))
                .await;
                let mut servers_out = vec![];
                let mut flat_tools = vec![];
                for (srv, res) in fetched {
                    match res {
                        Ok(list) => {
                            let dom_map = crate::mcp_domains::resolved_domain_map(&list);
                            let mut server_tools = Vec::with_capacity(list.len());
                            for t in &list {
                                let domain = dom_map.get(&t.name).cloned();
                                let mut s_item = json!({
                                    "name": t.name,
                                    "description": t.description,
                                    "risk": t.risk,
                                    "annotations": t.annotations,
                                    "inputSchema": t.input_schema,
                                });
                                let mut f_item = json!({
                                    "server": srv.name,
                                    "name": t.name,
                                    "description": t.description,
                                    "risk": t.risk,
                                    "annotations": t.annotations,
                                    "inputSchema": t.input_schema,
                                });
                                if let Some(ref d) = domain {
                                    s_item["domain"] = json!(d);
                                    f_item["domain"] = json!(d);
                                }
                                server_tools.push(s_item);
                                flat_tools.push(f_item);
                            }
                            servers_out.push(json!({
                                "server": srv.redacted(),
                                "tools": server_tools,
                            }));
                        }
                        Err(e) => {
                            servers_out.push(json!({
                                "server": srv.redacted(),
                                "tools": [],
                                "error": format!("{e:#}"),
                            }));
                        }
                    }
                }
                Ok(json!({ "servers": servers_out, "tools": flat_tools }))
            }
            methods::CONNECTORS_CALL_TOOL => {
                let cid = req_str(&a, "connectorId")?;
                let server_name = opt_str(&a, "server").unwrap_or("");
                let name = req_str(&a, "name")?;
                let input = a
                    .get("arguments")
                    .or_else(|| a.get("input"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let live = self
                    .ycp
                    .live_of(cid)
                    .ok_or_else(|| anyhow!("Connector `{cid}` is currently offline"))?;
                let servers = live.mcp_servers_snapshot();
                let srv = if !server_name.is_empty() {
                    servers.into_iter().find(|s| s.name == server_name)
                } else {
                    servers.into_iter().next()
                }
                .ok_or_else(|| anyhow!("Connector `{cid}` exposes no matching MCP server `{server_name}`"))?;
                let allow_stdio = self.connector_allow_stdio_mcp(cid);
                crate::ycp::mcp_client::call_tool(&srv, allow_stdio, name, input).await
            }
            methods::CONNECTORS_TEST => Box::pin(self.cmd_connectors_test(a)).await,
            methods::CONNECTORS_AUTH => Box::pin(self.cmd_connectors_auth(a)).await,
            methods::CONNECTORS_INSTALL => Box::pin(self.cmd_connectors_install(a)).await,
            other => Err(AppError::method_not_found(other).into()),
        }
    }

    fn cmd_bots_list(&self) -> Result<Value> {
        let bots = self.store.bots()?;
        let tasks = self.store.tasks(None, 400)?;
        let attention = self.store.attention(None)?;
        let interactions = self.store.interactions(None, Some(InteractionState::Pending), 200)?;
        let today = local_day(now_ms());
        let today_start = local_midnight(0);
        let rt_map: HashMap<String, (String, Option<String>, Option<f64>, usize)> = self
            .bots
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| {
                let st = if v.starting {
                    "starting".to_string()
                } else if v.compacting {
                    "compacting".to_string()
                } else if v.error.is_some() {
                    "error".to_string()
                } else {
                    v.status.clone().unwrap_or_else(|| "idle".to_string())
                };
                (k.clone(), (st, v.error.clone(), v.context, v.inbox.len()))
            })
            .collect();

        let list: Vec<Value> = bots
            .into_iter()
            .map(|b| {
                let bid = &b.config.id;
                let (rt_state, error, context, waiting) = rt_map
                    .get(bid)
                    .cloned()
                    .unwrap_or(("idle".into(), None, None, 0));
                let state = if !b.config.enabled { "disabled".into() } else { rt_state };
                let my_tasks: Vec<_> = tasks.iter().filter(|t| &t.bot_id == bid).cloned().collect();
                let my_att: Vec<_> = attention.iter().filter(|x| &x.bot_id == bid).cloned().collect();
                let my_int: Vec<_> = interactions.iter().filter(|x| &x.bot_id == bid).cloned().collect();
                let last_runs_vec = self.store.runs(bid, None, 20).unwrap_or_default();
                let mut last_runs = serde_json::Map::new();
                for r in last_runs_vec {
                    if !last_runs.contains_key(&r.routine_id) {
                        last_runs.insert(r.routine_id.clone(), serde_json::to_value(r).unwrap_or(Value::Null));
                    }
                }
                let bindings = self.store.bindings_for_bot(bid).unwrap_or_default();
                let tokens_today = self.tokens_on(bid, &today);
                let today_evs = self.store.events_since(bid, today_start, 500).unwrap_or_default();
                let mut f_filtered = 0usize;
                let mut f_recorded = 0usize;
                let mut f_routed = 0usize;
                for ev in &today_evs {
                    match ev.disposition {
                        EventDisposition::Filtered | EventDisposition::Ignored => f_filtered += 1,
                        EventDisposition::Recorded => f_recorded += 1,
                        EventDisposition::Queued
                        | EventDisposition::Delivered
                        | EventDisposition::Attached
                        | EventDisposition::Spawned => f_routed += 1,
                        EventDisposition::Held | EventDisposition::Observed => {}
                    }
                }
                let f_pending = my_int.iter().filter(|i| is_funnel_pending_interaction(i)).count();
                let f_auto = f_routed.saturating_sub(f_pending);
                json!({
                    "config": b.config,
                    "notes": b.notes,
                    "session": b.session,
                    "createdAt": b.created_at,
                    "updatedAt": b.updated_at,
                    "state": state,
                    "error": error,
                    "waiting": waiting,
                    "context": context,
                    "tasks": my_tasks,
                    "attention": my_att,
                    "interactions": my_int,
                    "lastRuns": last_runs,
                    "bindings": bindings,
                    "tokensToday": tokens_today,
                    "openSuggestions": self.store.count_open_suggestions(&b.config.id, now_ms()).unwrap_or(0),
                    "funnelToday": {
                        "received": today_evs.len(),
                        "filtered": f_filtered,
                        "recorded": f_recorded,
                        "routed": f_routed,
                        "autoDone": f_auto,
                        "pending": f_pending,
                    },
                })
            })
            .collect();
        Ok(json!({
            "bots": list,
            "gateway": self.ycp.status(),
        }))
    }

    fn cmd_bots_get(&self, id: &str) -> Result<Value> {
        let b = self.store.bot(id)?;
        let tasks = self.store.tasks(Some(id), 100)?;
        let attention = self.store.attention(Some(id))?;
        let interactions = self.store.interactions(Some(id), None, 50)?;
        let last_runs = self.store.runs(id, None, 20)?;
        let bindings = self.store.bindings_for_bot(id)?;
        let today = local_day(now_ms());
        let (status, error, context) = self
            .bots
            .lock()
            .unwrap()
            .get(id)
            .map(|r| (r.status.clone(), r.error.clone(), r.context))
            .unwrap_or((None, None, None));
        Ok(json!({
            "config": b.config,
            "notes": b.notes,
            "session": b.session,
            "createdAt": b.created_at,
            "updatedAt": b.updated_at,
            "status": status,
            "error": error,
            "contextPercent": context,
            "tasks": tasks,
            "attention": attention,
            "interactions": interactions,
            "lastRuns": last_runs,
            "bindings": bindings,
            "tokensToday": self.tokens_on(id, &today),
            "openSuggestions": self.store.count_open_suggestions(id, now_ms()).unwrap_or(0),
        }))
    }

    async fn cmd_bots_create(&self, a: Value) -> Result<Value> {
        let from_config = a.get("config").is_some_and(Value::is_object);
        let mut cfg: BotConfig = if from_config {
            super::helpers::parse_bot_config(&a["config"])?
        } else {
            let info = self.backend.host_info();
            let supported = self.backend.mcp_supported_agents();
            let tool = opt_str(&a, "agent")
                .or_else(|| opt_str(&a, "tool"))
                .map(str::to_string)
                .unwrap_or_else(|| default_tool(&info, &supported));
            let role = a["role"].as_str().unwrap_or("").trim().to_string();
            let name = opt_str(&a, "name")
                .map(str::to_string)
                .unwrap_or_else(|| default_name(&role));
            let mut prompt = crate::config::PromptSections::default();
            prompt.role = role;
            BotConfig {
                id: String::new(),
                name,
                avatar: opt_str(&a, "avatar").map(str::to_string),
                enabled: a["enabled"].as_bool().unwrap_or(true),
                dry_run: a["dryRun"].as_bool().unwrap_or(false),
                workspaces: serde_json::from_value(a.get("workspaces").cloned().unwrap_or_else(|| json!([])))
                    .unwrap_or_default(),
                bot: SessionSpec {
                    host: "local".into(),
                    cwd: a["cwd"].as_str().unwrap_or("").to_string(),
                    tool: tool.clone(),
                    model: opt_str(&a, "model").map(str::to_string),
                    effort: opt_str(&a, "effort").map(str::to_string),
                    permission_mode: Some(opt_str(&a, "permissionMode").unwrap_or("default").into()),
                    account_id: opt_str(&a, "accountId").map(str::to_string),
                },
                task: TaskDefaults {
                    tool,
                    model: opt_str(&a, "taskModel").map(str::to_string),
                    ..Default::default()
                },
                triggers: serde_json::from_value(a.get("triggers").cloned().unwrap_or_else(|| json!([])))
                    .unwrap_or_default(),
                notify: serde_json::from_value(a.get("notify").cloned().unwrap_or_else(|| json!(["app"])))
                    .unwrap_or_else(|_| vec!["app".into()]),
                rules: serde_json::from_value(a.get("rules").cloned().unwrap_or_else(|| json!([])))
                    .unwrap_or_default(),
                policy: serde_json::from_value(a.get("policy").cloned().unwrap_or_else(|| json!({})))
                    .unwrap_or_default(),
                owners: serde_json::from_value(a.get("owners").cloned().unwrap_or_else(|| json!([])))
                    .unwrap_or_default(),
                budget: Default::default(),
                routines: vec![],
                active_hours: None,
                prompt,
                sops: vec![],
                prompt_revision: 0,
                compact_at: 70,
                tidy_up: Default::default(),
                look_around: Default::default(),
            }
        };
        if cfg.id.trim().is_empty() {
            cfg.id = short_id("bot");
        }
        cfg.normalize();
        let allowed = self.backend.mcp_supported_agents();
        cfg.validate_with_allowed(Some(&allowed))?;
        let initial_role = a["role"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let lang = opt_str(&a, "lang").unwrap_or("zh").to_string();
        let onboard = a["onboard"].as_bool().unwrap_or(!from_config);
        let saved = self.save(cfg, "user").await?;
        let bot_row = self.store.bot(&saved.id)?;
        if saved.enabled && onboard && bot_row.session.is_some() {
            let role_line = initial_role
                .as_deref()
                .map(|r| format!("\nOwner's initial note about your role: {r}"))
                .unwrap_or_default();
            let lang_hint = if lang.to_ascii_lowercase().starts_with("en") {
                "English"
            } else {
                "Simplified Chinese"
            };
            let trigger = format!(
                "<onboarding lang=\"{}\" name=\"{}\">\n\
                 You were just created. Reply directly in {lang_hint} WITHOUT calling any tools, so your welcome message arrives right away.\n\
                 Speak FIRST with a warm, concise greeting and 3 short bullet points guiding the owner:\n\
                 1. Click \"Connect App\" above to connect Feishu or other apps in one step.\n\
                 2. Tell you in plain chat what role/name they want for you and which messages to silently filter, handle automatically, or ask for confirmation.\n\
                 3. Ask you anytime to set up recurring schedules or check today's filtered/handled messages.{role_line}\n\
                 </onboarding>",
                attr(&lang),
                attr(&saved.name),
            );
            self.push_trusted(&saved.id, trigger, true, TurnTrust::Owner);
        }
        Ok(json!({
            "botId": saved.id,
            "host": "local",
            "sessionId": bot_row.session.as_ref().map(|s| s.session_id.as_str()),
            "config": saved,
            "session": bot_row.session,
        }))
    }

    fn cmd_bots_funnel(&self, bot_id: &str, limit: usize) -> Result<Value> {
        let bot = self.store.bot(bot_id)?;
        let today_start = local_midnight(0);
        let today_evs = self.store.events_since(bot_id, today_start, 500)?;
        let pending = self
            .store
            .interactions(Some(bot_id), Some(InteractionState::Pending), 100)?
            .into_iter()
            .filter(is_funnel_pending_interaction)
            .count();
        let mut filtered = 0usize;
        let mut recorded = 0usize;
        let mut routed = 0usize;
        for ev in &today_evs {
            match ev.disposition {
                EventDisposition::Filtered | EventDisposition::Ignored => filtered += 1,
                EventDisposition::Recorded => recorded += 1,
                EventDisposition::Queued
                | EventDisposition::Delivered
                | EventDisposition::Attached
                | EventDisposition::Spawned => routed += 1,
                EventDisposition::Held | EventDisposition::Observed => {}
            }
        }
        let auto_done = routed.saturating_sub(pending);
        let recent = self.store.events(bot_id, None, limit, None)?;
        let rule_names: HashMap<&str, &str> = bot
            .config
            .rules
            .iter()
            .map(|r| (r.id.as_str(), if r.name.is_empty() { r.id.as_str() } else { r.name.as_str() }))
            .collect();
        let events: Vec<Value> = recent
            .into_iter()
            .map(|e| {
                let rname = e
                    .matched_rule_id
                    .as_deref()
                    .and_then(|rid| rule_names.get(rid).copied())
                    .map(str::to_string);
                let cname = self.connector_label(&e.connector_id);
                let mut v = serde_json::to_value(&e).unwrap_or(Value::Null);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("matchedRuleName".into(), json!(rname));
                    obj.insert("connectorName".into(), json!(cname));
                }
                v
            })
            .collect();
        Ok(json!({
            "botId": bot_id,
            "counts": {
                "received": today_evs.len(),
                "filtered": filtered,
                "recorded": recorded,
                "routed": routed,
                "autoDone": auto_done,
                "pending": pending,
            },
            "events": events,
        }))
    }

    async fn resume_or_requeue_task(&self, t: &mut TaskRow, msg: String) -> Result<()> {
        if t.last_report.as_ref().and_then(|r| r["state"].as_str()) == Some("released") {
            bail!("This adopted task was released back to a standalone session and cannot be resumed.");
        }
        if t.session_id.is_some() {
            match self.send_to_task(t, msg).await {
                Ok(()) => {
                    if t.state.is_terminal() || t.hold {
                        let now = now_ms();
                        if let Some(fresh) = self.store.update_task(&t.id, |fresh| {
                            fresh.state = TaskState::Working;
                            fresh.hold = false;
                            fresh.ended_at = None;
                            fresh.cleaned_at = None;
                            fresh.started_at = Some(now);
                            Ok(Some(fresh.clone()))
                        })? {
                            *t = fresh;
                        }
                        let _ = self.store.resolve_attention(None, Some(&t.id), now);
                        self.settle_task_interactions(
                            &t.id,
                            super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                            "superseded",
                            "owner (app)",
                            "Task retried",
                            Some("Task retried"),
                        )
                        .await;
                    }
                    return Ok(());
                }
                Err(e) if is_session_not_found(&e) => {
                    self.store.update_task(&t.id, |fresh| {
                        fresh.session_id = None;
                        fresh.state = TaskState::Queued;
                        fresh.hold = false;
                        fresh.ended_at = None;
                        fresh.cleaned_at = None;
                        Ok(Some(()))
                    })?;
                    t.session_id = None;
                    let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
                    self.settle_task_interactions(
                        &t.id,
                        super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                        "superseded",
                        "owner (app)",
                        "Task retried",
                        Some("Task retried"),
                    )
                    .await;
                    self.try_start(&t.id).await?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        self.store.update_task(&t.id, |fresh| {
            fresh.state = TaskState::Queued;
            fresh.hold = false;
            fresh.ended_at = None;
            fresh.cleaned_at = None;
            Ok(Some(()))
        })?;
        let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
        self.settle_task_interactions(
            &t.id,
            super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
            "superseded",
            "owner (app)",
            "Task retried",
            Some("Task retried"),
        )
        .await;
        self.try_start(&t.id).await?;
        Ok(())
    }

    pub(super) fn redacted_connector(
        &self,
        row: &ExternalConnectorRow,
        manifests: &[crate::ycp::protocol::ConnectorManifest],
    ) -> ExternalConnectorRow {
        let schema = manifests
            .iter()
            .find(|m| {
                (!row.manifest_dir.is_empty() && m.dir.eq_ignore_ascii_case(&row.manifest_dir))
                    || m.id == row.id
            })
            .map(|m| &m.config_schema);
        let mut out = row.clone();
        out.config = redact_connector_config(&row.config, schema);
        out
    }

    async fn cmd_connectors_test(&self, a: Value) -> Result<Value> {
        let raw_config = a.get("config").cloned().unwrap_or_else(|| json!({}));
        let existing = if let Some(cid) = opt_str(&a, "id").or_else(|| opt_str(&a, "connectorId")) {
            let row = self.store.external_connector(cid).map_err(|_| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "connector.notFound",
                    format!("Connector `{cid}` not found"),
                )
                .param("id", cid)
            })?;
            Some(row)
        } else {
            None
        };
        let mut config = match existing.as_ref() {
            Some(row) => merge_redacted_config(&row.config, &raw_config),
            None => raw_config,
        };
        let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), None);
        // Security: when testing an existing connector, ignore request `manifestId`/`manifestDir` completely
        // so callers cannot point a stored connector's un-redacted secrets at a different executable.
        let manifest = if let Some(row) = existing.as_ref() {
            if !row.manifest_dir.is_empty() {
                manifests
                    .iter()
                    .find(|m| m.dir.eq_ignore_ascii_case(&row.manifest_dir))
            } else {
                None
            }
        } else {
            let manifest_id = opt_str(&a, "manifestId");
            let manifest_dir = opt_str(&a, "manifestDir");
            manifests.iter().find(|m| {
                manifest_id.is_some_and(|id| m.id == id)
                    || manifest_dir.is_some_and(|d| m.dir.eq_ignore_ascii_case(d))
            })
        };

        // Read-only merge of a confirmed interactive auth session (NEVER consumes the session so
        // subsequent connectors.create / connectors.update can persist and consume it).
        if let Some(auth_sid) = opt_str(&a, "authSessionId") {
            let payload = self.auth_sessions.resolve_confirmed_readonly(
                auth_sid,
                existing.as_ref().map(|r| r.id.as_str()),
                opt_str(&a, "manifestId").or_else(|| manifest.map(|m| m.id.as_str())),
                opt_str(&a, "manifestDir").or_else(|| manifest.map(|m| m.dir.as_str())),
            )?;
            config = super::auth::merge_config_patch(config, &payload.config_patch);
        }

        // 1. Validate required configSchema fields if manifest is known
        if let Some(m) = manifest {
            if let Some(reqs) = m.config_schema["required"].as_array() {
                let mut missing = vec![];
                for r in reqs {
                    if let Some(key) = r.as_str() {
                        let empty = match config.get(key) {
                            None | Some(Value::Null) => true,
                            Some(Value::String(s)) => s.trim().is_empty(),
                            _ => false,
                        };
                        if empty {
                            missing.push(key.to_string());
                        }
                    }
                }
                if !missing.is_empty() {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("Missing required field(s): {}", missing.join(", ")),
                    }));
                }
            }
        }

        // 2. If command is available, run `<cmd> --check-config` with YCP_CONFIG_JSON (18s timeout).
        // Security: NEVER execute arbitrary `command`/`cwd` supplied in the request body.
        // - For existing connectors, trust ONLY persisted `row.command`/`row.cwd` (or `row.manifest_dir`'s manifest).
        // - For pre-creation tests (no `id`), trust ONLY a locally discovered manifest's `command`/`dir`.
        let (cmd_vec, cwd): (Vec<String>, String) = if let Some(row) = existing.as_ref() {
            let cmd = if !row.command.is_empty() {
                row.command.clone()
            } else {
                manifest.map(|m| m.command.clone()).unwrap_or_default()
            };
            let dir = if !row.cwd.is_empty() {
                row.cwd.clone()
            } else {
                manifest.map(|m| m.dir.clone()).unwrap_or_default()
            };
            (cmd, dir)
        } else {
            if let Some(m) = manifest {
                (m.command.clone(), m.dir.clone())
            } else {
                let passed_custom_cmd = a["command"].as_array().is_some_and(|arr| !arr.is_empty());
                if passed_custom_cmd {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.testUnverifiedCommand",
                        "Cannot execute an unverified command via connectors.test; select a discovered extension manifest or save the connector first.",
                    )
                    .into());
                }
                (vec![], String::new())
            }
        };

        if let Some((first, rest)) = cmd_vec.split_first() {
            let (prog, extra) = ycp::resolve_managed_program(first);
            let mut cmd = tokio::process::Command::new(&prog);
            if let Some(arg) = extra {
                cmd.arg(arg);
            }
            cmd.args(rest)
                .arg("--check-config")
                .env("PYTHONUTF8", "1")
                .env("PYTHONUNBUFFERED", "1")
                .env("YCP_CONFIG_JSON", config.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            {
                cmd.creation_flags(0x0800_0000);
            }
            if !cwd.is_empty() {
                cmd.current_dir(&cwd);
            }
            match tokio::time::timeout(std::time::Duration::from_secs(18), ycp::output_tokio(cmd))
                .await
            {
                Ok(Ok(out)) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if let Some(parsed) = stdout
                        .lines()
                        .rev()
                        .find_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
                    {
                        let ok = parsed["ok"].as_bool().unwrap_or(out.status.success());
                        return Ok(json!({
                            "ok": ok,
                            "detail": parsed["detail"].as_str(),
                            "error": parsed["error"].as_str(),
                        }));
                    }
                    if out.status.success() {
                        return Ok(json!({ "ok": true, "detail": "Configuration verified" }));
                    }
                    let combined = format!("{stderr} {stdout}").to_ascii_lowercase();
                    // Graceful fallback when a third-party connector does not implement --check-config
                    if combined.contains("unrecognized arguments: --check-config")
                        || combined.contains("unknown option")
                    {
                        return Ok(json!({ "ok": true, "detail": "Configuration format validated" }));
                    }
                    let msg = stderr.trim();
                    return Ok(json!({
                        "ok": false,
                        "error": if msg.is_empty() { "Connector validation failed" } else { msg },
                    }));
                }
                Ok(Err(e)) => {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("Failed to start connector runtime `{prog}`: {e}"),
                    }));
                }
                Err(_) => {
                    return Ok(json!({
                        "ok": false,
                        "error": "Connection test timed out after 18s",
                    }));
                }
            }
        }

        Ok(json!({ "ok": true, "detail": "Configuration format validated" }))
    }

    async fn cmd_connectors_install(&self, a: Value) -> Result<Value> {
        let source = req_str(&a, "source")?;
        if source.starts_with('-') {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.installSourceLeadingDash",
                "Connector install source must not start with `-`",
            )
            .into());
        }
        let ext_root = self.backend.data_dir().join("extensions").join("connectors");
        std::fs::create_dir_all(&ext_root)?;

        let is_git = is_allowed_git_source(source);
        let lower_src = source.to_ascii_lowercase();
        if !is_git && (lower_src.contains("::") || lower_src.starts_with("file:") || lower_src.starts_with("ssh:") || lower_src.starts_with("git:") || lower_src.starts_with("git@")) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.installSourceUnsafe",
                "Unsupported or unsafe connector install source URL",
            )
            .into());
        }

        let staging_root = self
            .backend
            .data_dir()
            .join("tmp")
            .join(format!("conn-install-{}", short_id("st")));
        std::fs::create_dir_all(&staging_root)?;
        let _staging_guard = TempDirGuard(staging_root.clone());

        let src_dir = if is_git {
            // Cross-platform empty directory for `core.hooksPath` (works on Windows where `/dev/null` does not).
            let empty_hooks_dir = staging_root.join(".empty-hooks");
            std::fs::create_dir_all(&empty_hooks_dir)?;
            let clone_dir = staging_root.join("repo");
            let hooks_cfg = format!("core.hooksPath={}", empty_hooks_dir.display());
            let mut cmd = tokio::process::Command::new("git");
            cmd.env("GIT_OPTIONAL_LOCKS", "0")
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                // Place `-c` security overrides BEFORE the `clone` subcommand so git enforces them during clone.
                .args([
                    "-c",
                    "protocol.ext.allow=never",
                    "-c",
                    "protocol.file.allow=never",
                    "-c",
                    "core.symlinks=false",
                    "-c",
                    &hooks_cfg,
                    "-c",
                    "submodule.recurse=false",
                    "clone",
                    "--depth",
                    "1",
                    "--",
                    source,
                ])
                .arg(&clone_dir);
            #[cfg(windows)]
            {
                cmd.creation_flags(0x0800_0000);
            }
            let out = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output())
                .await
                .map_err(|_| anyhow!("git clone timed out after 60s"))?;
            match out {
                Ok(o) if o.status.success() => clone_dir,
                Ok(o) => {
                    let err = String::from_utf8_lossy(&o.stderr);
                    bail!("git clone failed: {}", err.trim());
                }
                Err(e) => {
                    bail!("Failed to run git: {e}");
                }
            }
        } else {
            let p = Path::new(source);
            if !p.is_dir() {
                bail!("Directory not found: {source}");
            }
            p.to_path_buf()
        };

        let mf_path = src_dir.join("manifest.json");
        let mf_meta = std::fs::symlink_metadata(&mf_path)
            .map_err(|_| anyhow!("No manifest.json found in `{source}`"))?;
        if mf_meta.file_type().is_symlink() || !mf_meta.is_file() {
            bail!("manifest.json in `{source}` must be a regular file");
        }
        let raw = std::fs::read_to_string(&mf_path)?;
        let manifest: crate::ycp::protocol::ConnectorManifest = serde_json::from_str(&raw)
            .map_err(|e| anyhow!("Invalid manifest.json: {e}"))?;
        validate_connector_id(&manifest.id)?;
        if !manifest
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            bail!("Invalid connector id `{}` in manifest.json (expected lowercase a-z, 0-9, -)", manifest.id);
        }

        let dest = ext_root.join(&manifest.id);
        let canon_src = std::fs::canonicalize(&src_dir)?;
        let canon_ext_root = std::fs::canonicalize(&ext_root)?;
        let canon_dest_planned = canon_ext_root.join(&manifest.id);
        // Reject any overlap between source and either the extensions root (where stage_dest is created)
        // or the final destination path, even on fresh installs before `dest` exists.
        if canon_src == canon_ext_root
            || canon_ext_root.starts_with(&canon_src)
            || canon_src == canon_dest_planned
            || canon_src.starts_with(&canon_dest_planned)
            || canon_dest_planned.starts_with(&canon_src)
        {
            bail!(
                "Source directory `{}` overlaps installation destination `{}`",
                src_dir.display(),
                dest.display()
            );
        }
        let dest_existed = match std::fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    bail!("Refusing to overwrite symlink or non-directory at `{}`", dest.display());
                }
                let canon_dest = std::fs::canonicalize(&dest)?;
                if canon_src == canon_dest
                    || canon_src.starts_with(&canon_dest)
                    || canon_dest.starts_with(&canon_src)
                {
                    bail!("Source directory overlaps installation destination `{}`", dest.display());
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };

        // Stage into a sibling directory and swap atomically so copy failures never destroy an existing connector.
        let stage_dest = ext_root.join(format!(".{}.install-{}", manifest.id, short_id("tmp")));
        let _stage_dest_guard = TempDirGuard(stage_dest.clone());
        let src_clone = src_dir.clone();
        let stage_clone = stage_dest.clone();
        tokio::task::spawn_blocking(move || copy_dir_filtered(&src_clone, &stage_clone, 0))
            .await
            .map_err(|e| anyhow!("Connector copy task failed: {e}"))??;

        if dest_existed {
            let backup_dest = ext_root.join(format!(".{}.bak-{}", manifest.id, short_id("tmp")));
            std::fs::rename(&dest, &backup_dest)?;
            if let Err(e) = std::fs::rename(&stage_dest, &dest) {
                let _ = std::fs::rename(&backup_dest, &dest);
                return Err(e.into());
            }
            let _ = std::fs::remove_dir_all(&backup_dest);
        } else {
            std::fs::rename(&stage_dest, &dest)?;
        }

        let discovered = ycp::discover_local_manifests(&self.backend.data_dir(), None);
        let installed = discovered.into_iter().find(|m| m.id == manifest.id);
        self.changed();
        Ok(json!({ "installed": true, "manifest": installed }))
    }

    async fn cmd_connectors_create(&self, a: Value) -> Result<Value> {
        let name = req_str(&a, "name")?;
        let id = opt_str(&a, "id")
            .map(str::to_string)
            .unwrap_or_else(|| short_id("ext"));
        validate_connector_id(&id)?;
        if self.store.external_connector(&id).is_ok() {
            return Err(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "connector.alreadyExists",
                format!("Connector `{id}` already exists"),
            )
            .param("id", id.as_str())
            .into());
        }
        let mode = match opt_str(&a, "mode").unwrap_or("standalone") {
            "managed" => "managed".to_string(),
            _ => "standalone".to_string(),
        };
        let enabled = a["enabled"].as_bool().unwrap_or(true);
        let command: Vec<String> = a["command"]
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let cwd = a["cwd"].as_str().unwrap_or("").trim().to_string();
        let mut config = a.get("config").cloned().unwrap_or_else(|| json!({}));
        let manifest_dir = a["manifestDir"].as_str().unwrap_or("").trim().to_string();
        let auth_sid = opt_str(&a, "authSessionId").map(str::to_string);
        let claim_owner_from_auth = a["claimOwnerFromAuth"].as_bool().unwrap_or(true);

        let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), None);
        let matched_manifest = if !manifest_dir.is_empty() {
            manifests
                .iter()
                .find(|m| m.dir.eq_ignore_ascii_case(&manifest_dir))
        } else {
            opt_str(&a, "manifestId").and_then(|mid| manifests.iter().find(|m| m.id == mid))
        };

        let auth_payload = if let Some(ref sid) = auth_sid {
            let payload = self.auth_sessions.resolve_confirmed_readonly(
                sid,
                None,
                opt_str(&a, "manifestId").or_else(|| matched_manifest.map(|m| m.id.as_str())),
                if !manifest_dir.is_empty() {
                    Some(manifest_dir.as_str())
                } else {
                    matched_manifest.map(|m| m.dir.as_str())
                },
            )?;
            config = super::auth::merge_config_patch(config, &payload.config_patch);
            Some(payload)
        } else {
            None
        };

        let (raw_token, token_hash, token_prefix) = ycp::generate_token(&id);
        let now = now_ms();
        let row = ExternalConnectorRow {
            id: id.clone(),
            name: name.to_string(),
            mode: mode.clone(),
            enabled,
            token_hash,
            token_prefix,
            command,
            cwd,
            config,
            manifest_dir,
            created_at: now,
            updated_at: now,
        };
        self.store.save_external_connector(&row)?;
        let _ = self
            .store
            .kv_set(ycp::CONFIG_UPDATED_AT_KV_NS, &id, Some(&now.to_string()));
        self.invalidate_mcp_tools_cache(&id);

        if mode == "managed" {
            let _ = self.store.kv_set("_managed_tokens", &id, Some(&raw_token));
        }

        let mut newly_bound_bots = vec![];
        // Optional initial Bot bindings
        if let Some(arr) = a["bindings"].as_array() {
            let mut bindings = vec![];
            for item in arr {
                let Some(bot_id) = item["botId"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if self.store.bot(bot_id).is_err() {
                    continue;
                }
                let scopes: Vec<String> = item["scopes"]
                    .as_array()
                    .map(|s| s.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_else(|| DEFAULT_SCOPES.iter().map(|s| (*s).to_string()).collect());
                let b_enabled = item["enabled"].as_bool().unwrap_or(true);
                if b_enabled {
                    newly_bound_bots.push(bot_id.to_string());
                }
                bindings.push(ConnectorBindingRow {
                    id: short_id("bnd"),
                    connector_id: id.clone(),
                    bot_id: bot_id.into(),
                    enabled: b_enabled,
                    scopes,
                    meta: item.get("meta").cloned().unwrap_or_else(|| json!({})),
                    created_at: now,
                });
            }
            if !bindings.is_empty() {
                self.store.replace_connector_bindings(&id, &bindings)?;
            }
        }

        // Consume interactive auth session ONLY AFTER persistence succeeded.
        if let Some(ref sid) = auth_sid {
            self.auth_sessions.consume(sid);
        }

        if claim_owner_from_auth {
            if let Some(owner) = auth_payload.as_ref().and_then(|p| p.owner_hint.as_ref()) {
                self.apply_auth_owner_claim(&row.id, &owner.id, &newly_bound_bots).await;
            }
        }

        let started_managed = row.enabled && row.mode == "managed" && !row.command.is_empty();
        if started_managed {
            self.ycp.start_managed(self.arc(), row.clone(), Some(raw_token.clone()));
        }
        if row.enabled && !newly_bound_bots.is_empty() {
            if started_managed {
                self.schedule_connector_connected_notify(row.id.clone(), row.name.clone(), newly_bound_bots);
            } else {
                for bid in newly_bound_bots {
                    self.notify_bot_connector_connected(&bid, &row.id, &row.name);
                }
            }
        }
        self.changed();
        Ok(json!({
            "connector": self.redacted_connector(&row, &manifests),
            "token": raw_token,
            "bindings": self.store.bindings_for_connector(&id)?,
            "gateway": self.ycp.status(),
        }))
    }

    /// Hand to Bot (P2): adopt an existing regular coding session in-place as a managed Bot task
    /// without killing its process or losing conversation history. Rolls back cleanly on error.
    async fn cmd_bots_adopt_session(&self, a: Value) -> Result<Value> {
        let bot_id = req_str(&a, "botId")?;
        let session_id = req_str(&a, "sessionId")?;
        let goal = opt_str(&a, "goal").map(|s| truncate(s, 600)).unwrap_or_default();
        let notify_on_done = a["notifyOnDone"].as_bool().unwrap_or(true);

        let bot = self.store.bot(bot_id)?;
        if !bot.config.enabled {
            bail!("Bot `{}` is disabled; enable it before handing over a session.", bot.config.name);
        }
        // Per-session in-flight dedupe guard prevents duplicate TaskRows on concurrent requests.
        if !self.adopting_sessions.lock().unwrap().insert(session_id.to_string()) {
            return Err(AppError::coded(
                error_codes::BUSY,
                "bots.adoptInFlight",
                "This session is already being handed over to a Bot",
            )
            .into());
        }
        struct AdoptGuard<'a>(&'a Engine, String);
        impl Drop for AdoptGuard<'_> {
            fn drop(&mut self) {
                self.0.adopting_sessions.lock().unwrap().remove(&self.1);
            }
        }
        let _adopt_guard = AdoptGuard(self, session_id.to_string());

        if let Some(existing) = self.store.task_by_session(session_id)? {
            if existing.active() || existing.state == TaskState::Ready {
                bail!("Session `{session_id}` is already managed by a Bot task ({}).", existing.id);
            }
        }

        // Inspect live session info via daemon `session.list`
        let list = self.rpc("session.list", json!({})).await?;
        let info = list
            .as_array()
            .and_then(|arr| arr.iter().find(|s| s["id"].as_str() == Some(session_id)))
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "session.notFound",
                    format!("Session not found: {session_id}"),
                )
                .param("id", session_id)
            })?
            .clone();

        if !info["bot"].is_null() {
            bail!("Session `{session_id}` already belongs to a Bot.");
        }
        if !info["parentId"].is_null() || info["sideChat"].as_bool() == Some(true) {
            bail!("Side chat sessions cannot be adopted directly.");
        }
        if !info["review"].is_null() {
            bail!("Code review sessions cannot be adopted directly.");
        }
        if info["mode"].as_str().unwrap_or("structured") != "structured" {
            bail!("Only structured AI chat sessions can be handed over to a Bot.");
        }
        let Some(agent_id) = super::session_agent_id(&info) else {
            bail!("Only AI coding sessions can be handed over to a Bot.");
        };
        let allowed = self.backend.mcp_supported_agents();
        if !crate::config::is_valid_bot_agent_for(&agent_id, Some(&allowed)) {
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.toolUnsupported",
                format!("Only AI agents with MCP enabled can be handed over to a Bot: {agent_id}"),
            )
            .param("tool", agent_id.as_str())
            .param("agent", agent_id.as_str())
            .into());
        }

        let cwd = info["cwd"].as_str().unwrap_or("").to_string();
        let raw_title = info["title"].as_str().unwrap_or("").trim();
        let fallback_title = cwd
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("Adopted session");
        let title = truncate(if raw_title.is_empty() { fallback_title } else { raw_title }, 80);
        let worktree = info.get("worktree").filter(|v| v.is_object()).cloned();
        let workspace = worktree
            .as_ref()
            .and_then(|w| w["repoRoot"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cwd)
            .to_string();
        let branch = worktree
            .as_ref()
            .and_then(|w| w["branch"].as_str())
            .unwrap_or("")
            .to_string();
        let mode = if worktree.is_some() { "worktree" } else { "repo" };

        let now = now_ms();
        let task = TaskRow {
            id: short_id("tsk"),
            bot_id: bot_id.to_string(),
            host: "local".into(),
            session_id: Some(session_id.to_string()),
            state: TaskState::Working,
            title: title.clone(),
            event_ids: vec![],
            threads: vec![],
            cwd: cwd.clone(),
            workspace,
            worktree,
            spec: json!({
                "adopted": true,
                "adoptedSessionId": session_id,
                "mode": mode,
                "agent": agent_id,
                "tool": agent_id,
                "goal": goal,
                "notifyOnDone": notify_on_done,
            }),
            last_report: None,
            hold: false,
            manual: false,
            created_at: now,
            started_at: Some(now),
            ended_at: None,
            cleaned_at: None,
        };

        // Step 1: persist TaskRow
        self.store.spawn(&task, &[], None)?;

        // Step 2: bind in-place via `session.setBot` (does not restart the live process)
        let link = self.link(&bot.config, "task", Some(&task.id));
        if let Err(e) = self
            .rpc("session.setBot", json!({ "sessionId": session_id, "bot": link }))
            .await
        {
            let _ = self.store.delete_task(&task.id);
            return Err(e);
        }

        // Step 3: ensure Bot session exists and deliver trusted `<adopted>` notification; rollback on failure
        if let Err(e) = self.ensure_session(bot_id).await {
            let _ = self
                .rpc("session.setBot", json!({ "sessionId": session_id, "bot": Value::Null }))
                .await;
            let _ = self.store.delete_task(&task.id);
            return Err(e);
        }

        let goal_block = if goal.is_empty() {
            "No specific goal was provided yet. Acknowledge concisely in one line and ask what outcome the owner wants for this session.".to_string()
        } else {
            format!("Owner goal: {goal}\nContinue steering this task via `send_task(task_id=\"{}\", ...)` and keep the owner updated{}.", task.id, if notify_on_done { " (notify via configured channels when ready or blocked)" } else { "" })
        };
        let branch_attr = if branch.is_empty() {
            String::new()
        } else {
            format!(" branch=\"{}\"", attr(&branch))
        };
        let note = format!(
            "<adopted task=\"{}\" session=\"{}\" title=\"{}\" tool=\"{}\" cwd=\"{}\"{branch_attr}>\nThe owner just handed an existing live coding session over to you in-place (its conversation history and workspace remain intact).\n{goal_block}\n</adopted>",
            task.id,
            attr(session_id),
            attr(&title),
            attr(&agent_id),
            attr(&cwd),
        );
        self.push_trusted(bot_id, note, true, TurnTrust::Owner);
        self.changed();
        Ok(json!({ "task": task }))
    }

    /// Release an adopted (or active) task session back into a standalone regular session without touching its history or worktree.
    async fn cmd_bots_release_session(&self, a: Value) -> Result<Value> {
        let task = if let Some(tid) = opt_str(&a, "taskId") {
            self.store.task(tid)?
        } else if let Some(sid) = opt_str(&a, "sessionId") {
            self.store.task_by_session(sid)?.ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.noTaskManagesSession",
                    format!("No Bot task manages session {sid}"),
                )
                .param("sessionId", sid)
            })?
        } else {
            bail!("Provide `taskId` or `sessionId`");
        };

        let Some(ref sid) = task.session_id else {
            bail!("Task `{}` has no active session to release.", task.id);
        };
        if let Err(e) = self
            .rpc("session.setBot", json!({ "sessionId": sid, "bot": Value::Null }))
            .await
        {
            if !is_session_not_found(&e) {
                return Err(e);
            }
        }
        if let Some(priors) = task.spec["priorSessions"].as_array() {
            for p in priors {
                if let Some(psid) = p["sessionId"].as_str() {
                    if psid != sid {
                        let _ = self
                            .rpc("session.setBot", json!({ "sessionId": psid, "bot": Value::Null }))
                            .await;
                    }
                }
            }
        }
        // Settle pending task cards (`task_ready`, `task_decision`) BEFORE clearing `session_id`/`worktree`
        // on the task row so `emit_interaction_card_with_fallback` still recognizes `sid` as owned by
        // this task and delivers the settled receipt (with branch metadata) to both the Bot and released session.
        self.settle_task_interactions(
            &task.id,
            super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
            "superseded",
            "owner (app)",
            "Released back to standalone session",
            Some("Released back to standalone session"),
        )
        .await;
        let now = now_ms();
        self.store.update_task(&task.id, |fresh| {
            fresh.state = TaskState::Done;
            fresh.session_id = None;
            fresh.worktree = None;
            fresh.ended_at = Some(now);
            fresh.cleaned_at = Some(now);
            fresh.last_report = Some(json!({
                "state": "released",
                "summary": "Released back to standalone session by owner",
                "at": now,
            }));
            Ok(Some(()))
        })?;
        self.task_busy.lock().unwrap().remove(&task.id);
        self.store.resolve_attention(None, Some(&task.id), now)?;
        self.release_task_desktop(&task).await;
        self.start_queued(&task.bot_id).await;
        self.changed();
        Ok(json!({ "ok": true, "taskId": task.id }))
    }

    /// Defer waking offered Bots until a newly spawned managed connector finishes YCP `initialize`
    /// (with a short fallback timer so failed/slow startups still wake the Bot cleanly).
    pub(super) fn schedule_connector_connected_notify(
        &self,
        connector_id: String,
        connector_name: String,
        bot_ids: Vec<String>,
    ) {
        let mut eligible = Vec::new();
        for bid in bot_ids {
            let Ok(row) = self.store.bot(&bid) else { continue };
            if !row.config.enabled || row.session.is_none() {
                continue;
            }
            let has_offer = self
                .bots
                .lock()
                .unwrap()
                .get(&bid)
                .is_some_and(|rt| !rt.offered_connectors.is_empty());
            if has_offer {
                eligible.push((bid, connector_name.clone()));
            }
        }
        if eligible.is_empty() {
            return;
        }
        {
            let mut map = self.pending_connect_notifies.lock().unwrap();
            map.entry(connector_id.clone()).or_default().extend(eligible);
        }
        if self.ycp.live_of(&connector_id).is_some() {
            self.flush_connector_connected_notifies(&connector_id);
            return;
        }
        let me = self.arc();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            me.flush_connector_connected_notifies(&connector_id);
        });
    }

    /// Wake a Bot with a trusted continuation notice when an external app it offered (or was bound to) connects.
    pub(super) fn notify_bot_connector_connected(&self, bot_id: &str, connector_id: &str, connector_name: &str) {
        let Ok(row) = self.store.bot(bot_id) else {
            return;
        };
        if !row.config.enabled || row.session.is_none() {
            return;
        }
        // Re-verify the connector still exists, is enabled, and remains bound to this Bot
        // (protects deferred 4s fallback wakeups if the owner disabled/unbound/deleted it meanwhile).
        let still_bound = self
            .store
            .external_connector(connector_id)
            .is_ok_and(|ext| ext.enabled)
            && self
                .store
                .binding(connector_id, bot_id)
                .ok()
                .flatten()
                .is_some_and(|b| b.enabled);
        if !still_bound {
            return;
        }
        // Only auto-wake if the Bot explicitly offered a connector in chat and is waiting for the user
        // to connect it; silent admin re-binds must not interrupt unrelated idle Bots or alter turn trust.
        let should_wake = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            if !rt.offered_connectors.is_empty() {
                rt.offered_connectors.clear();
                true
            } else {
                false
            }
        };
        if !should_wake {
            return;
        }
        let safe_name = crate::prompt::sanitize_connector_inline_text(connector_name, 80);
        let note = format!(
            "<connector-connected id=\"{}\" name=\"{}\">\nThe owner just connected and bound \"{}\" to you. Briefly acknowledge that it is now connected and continue any pending request using `yi_mcp` (`mcp_guide()` / `mcp_call`) if it exposes MCP tools (for IM/chat connectors without an owner claimed yet, remind them to DM the bot \"hello\" once).\n</connector-connected>",
            attr(&crate::prompt::sanitize_connector_inline_text(connector_id, 64)),
            attr(&safe_name),
            safe_name,
        );
        self.push_trusted(bot_id, note, true, TurnTrust::Owner);
    }

    async fn cmd_connectors_update(&self, a: Value) -> Result<Value> {
        let id = req_str(&a, "id")?;
        let mut row = self.store.external_connector(id)?;
        let prev_mode = row.mode.clone();
        let prev_command = row.command.clone();
        let prev_cwd = row.cwd.clone();
        let prev_manifest_dir = row.manifest_dir.clone();
        let auth_sid = opt_str(&a, "authSessionId").map(str::to_string);
        let claim_owner_from_auth = a["claimOwnerFromAuth"].as_bool().unwrap_or(true);

        // Validate interactive auth session scope BEFORE mutating or saving the connector.
        let auth_payload = if let Some(ref sid) = auth_sid {
            Some(
                self.auth_sessions
                    .resolve_confirmed_readonly(sid, Some(&row.id), None, None)?,
            )
        } else {
            None
        };

        if let Some(n) = opt_str(&a, "name") {
            row.name = n.into();
        }
        if let Some(m) = opt_str(&a, "mode") {
            row.mode = if m == "managed" { "managed".into() } else { "standalone".into() };
        }
        if let Some(e) = a["enabled"].as_bool() {
            row.enabled = e;
        }
        if let Some(arr) = a["command"].as_array() {
            row.command = arr.iter().filter_map(Value::as_str).map(str::to_string).collect();
        }
        if let Some(c) = a["cwd"].as_str() {
            row.cwd = c.trim().to_string();
        }
        if let Some(md) = a["manifestDir"].as_str() {
            row.manifest_dir = md.trim().to_string();
        }
        let target_changed = row.command != prev_command
            || row.cwd != prev_cwd
            || row.mode != prev_mode
            || row.manifest_dir != prev_manifest_dir;
        // Prevent secret transplantation: refuse to preserve masked `"********"` secrets (or carry over
        // existing secrets implicitly) when execution target (`command`, `cwd`, `mode`, or `manifestDir`) changes.
        // Merge strictly in order: existing.config <- redacted form config <- authSession.configPatch
        // so `********` placeholders in the form never clobber freshly authorized credentials.
        if let Some(cfg) = a.get("config").filter(|v| v.is_object()) {
            if target_changed && config_contains_redacted_secret(cfg) {
                let reason =
                    "Connector command, cwd, mode, or manifestDir changed; please re-enter masked secret values";
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.invalidInstance",
                    reason,
                )
                .param("cause", reason)
                .into());
            }
            row.config = merge_redacted_config(&row.config, cfg);
        } else if target_changed {
            let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), None);
            let schema = manifests
                .iter()
                .find(|m| {
                    (!prev_manifest_dir.is_empty() && m.dir.eq_ignore_ascii_case(&prev_manifest_dir))
                        || m.id == row.id
                })
                .map(|m| &m.config_schema);
            if redact_connector_config(&row.config, schema) != row.config {
                let reason =
                    "Connector command, cwd, mode, or manifestDir changed; please re-enter masked secret values";
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.invalidInstance",
                    reason,
                )
                .param("cause", reason)
                .into());
            }
        }
        if let Some(ref payload) = auth_payload {
            row.config = super::auth::merge_config_patch(row.config, &payload.config_patch);
        }
        // When switching standalone -> managed (or if managed token is missing), always rotate token
        // and kick any live standalone WS session so prior credentials cannot persist across modes.
        // When switching managed -> standalone, rotate a fresh token so the caller can immediately display it.
        // Stop managed child and persist DB BEFORE clearing `_managed_tokens` or kicking WS so a DB failure never leaves dirty state.
        let mut revealed_token: Option<String> = None;
        let mut pending_managed_tok: Option<Option<String>> = None;
        let mut kick_reason: Option<&'static str> = None;
        if row.mode == "managed" {
            let switched_to_managed = prev_mode != "managed";
            if switched_to_managed
                || self.store.kv_get("_managed_tokens", &row.id).ok().flatten().is_none()
            {
                let (raw_token, token_hash, token_prefix) = ycp::generate_token(&row.id);
                row.token_hash = token_hash;
                row.token_prefix = token_prefix;
                pending_managed_tok = Some(Some(raw_token));
            }
            if switched_to_managed {
                kick_reason = Some("Connector switched to managed mode");
            }
        } else if prev_mode == "managed" {
            let (raw_token, token_hash, token_prefix) = ycp::generate_token(&row.id);
            row.token_hash = token_hash;
            row.token_prefix = token_prefix;
            pending_managed_tok = Some(None);
            kick_reason = Some("Connector switched to standalone mode");
            revealed_token = Some(raw_token);
        }
        row.updated_at = now_ms();
        self.store.save_external_connector(&row)?;
        // Bump config-updated marker strictly on explicit create/update (monotonically > previous),
        // never on enable/disable toggles or token rotations.
        let prev_cfg_ts = self
            .store
            .kv_get(ycp::CONFIG_UPDATED_AT_KV_NS, &row.id)
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(row.created_at);
        let cfg_updated_at = row.updated_at.max(prev_cfg_ts.saturating_add(1));
        let _ = self
            .store
            .kv_set(ycp::CONFIG_UPDATED_AT_KV_NS, &row.id, Some(&cfg_updated_at.to_string()));

        // Consume interactive auth session ONLY AFTER DB save succeeds.
        if let Some(ref sid) = auth_sid {
            self.auth_sessions.consume(sid);
        }
        if claim_owner_from_auth {
            if let Some(owner) = auth_payload.as_ref().and_then(|p| p.owner_hint.as_ref()) {
                let bound_bots: Vec<String> = self
                    .store
                    .bindings_for_connector(&row.id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|b| b.enabled)
                    .map(|b| b.bot_id)
                    .collect();
                self.apply_auth_owner_claim(&row.id, &owner.id, &bound_bots).await;
            }
        }

        self.invalidate_mcp_tools_cache(&row.id);
        if !(row.enabled && row.mode == "managed" && !row.command.is_empty()) {
            self.ycp.stop_managed(&row.id);
        }
        if let Some(tok_opt) = pending_managed_tok {
            let _ = self.store.kv_set("_managed_tokens", &row.id, tok_opt.as_deref());
        }
        if let Some(reason) = kick_reason {
            self.ycp.kick(&row.id, reason);
        }
        if row.enabled && row.mode == "managed" && !row.command.is_empty() {
            let raw_tok = self.store.kv_get("_managed_tokens", &row.id).ok().flatten();
            self.ycp.start_managed(self.arc(), row.clone(), raw_tok);
        } else if !row.enabled {
            self.ycp.kick(&row.id, "Connector disabled");
        } else {
            self.push_bindings_updated(&row.id);
        }
        self.changed();
        let manifests = ycp::discover_local_manifests(&self.backend.data_dir(), None);
        let mut out = json!({ "connector": self.redacted_connector(&row, &manifests) });
        if let Some(tok) = revealed_token {
            out["token"] = json!(tok);
            out["gateway"] = json!(self.ycp.status());
        }
        Ok(out)
    }
}

fn config_contains_redacted_secret(v: &Value) -> bool {
    match v {
        Value::String(s) => s == REDACTED_SECRET,
        Value::Array(arr) => arr.iter().any(config_contains_redacted_secret),
        Value::Object(map) => map.values().any(config_contains_redacted_secret),
        _ => false,
    }
}

fn is_allowed_git_source(source: &str) -> bool {
    if source.is_empty() || source.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some(rest) = source.strip_prefix("https://").or_else(|| source.strip_prefix("http://")) {
        return !rest.is_empty() && !rest.starts_with('-');
    }
    if let Some(rest) = source.strip_prefix("git@") {
        let Some((host, path)) = rest.split_once(':') else {
            return false;
        };
        return !host.is_empty()
            && !host.starts_with('-')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            && !path.is_empty()
            && !path.starts_with('-');
    }
    false
}

const MAX_COPY_DIR_DEPTH: usize = 32;

fn is_reparse_or_symlink(path: &Path, ft: &std::fs::FileType) -> bool {
    if ft.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if let Ok(md) = std::fs::symlink_metadata(path) {
            if (md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return true;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    false
}

fn copy_dir_filtered(src: &Path, dst: &Path, depth: usize) -> Result<()> {
    if depth > MAX_COPY_DIR_DEPTH {
        bail!("Connector directory nesting exceeds maximum depth ({MAX_COPY_DIR_DEPTH})");
    }
    std::fs::create_dir_all(dst)?;
    let canon_dst = std::fs::canonicalize(dst).ok();
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if matches!(name_s.as_ref(), ".git" | "__pycache__" | "node_modules" | "target") {
            continue;
        }
        let ft = entry.file_type()?;
        let from = entry.path();
        if is_reparse_or_symlink(&from, &ft) {
            continue;
        }
        if let Some(ref cd) = canon_dst {
            if std::fs::canonicalize(&from).ok().as_ref() == Some(cd) {
                continue;
            }
        }
        let to = dst.join(&name);
        if ft.is_dir() {
            copy_dir_filtered(&from, &to, depth + 1)?;
        } else if ft.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}
