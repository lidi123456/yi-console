//! MCP tool execution for daemon-hosted Bot sessions (`yi_bot`) and task sessions (`yi_task`).
//!
//! Enforces TurnTrust, L1 rule policy overrides, ActionPolicy (`auto` / `confirm` / `deny`),
//! dry-run mode, sensitive config-change confirmations, and live YCP v1 connector calls.

use super::helpers::{
    attr, clip, local_midnight, merge_patch, normalize_config_patch_aliases, now_ms,
    resolve_memory_scope, resolve_spawn_location, scratch_dir, sensitive_changes, short_id,
    task_view, truncate,
};
use super::{Engine, Inbox, TurnTrust, MAX_SOP_REVIEWS};
use crate::builtin;
use crate::config::{BotConfig, PolicyDecision};
use crate::guides;
use crate::mcp_domains;
use crate::rules::{evaluate_rules, IngressRule, RuleInput};
use crate::store::{EventDisposition, InteractionRow, OutboxRow, TaskRow, TaskState};
use crate::tools::{self, BOT_SERVER, EXT_MCP_SERVER, TASK_SERVER};
use crate::ycp::mcp_client;
use crate::ycp::protocol::{InteractionOption, McpServerRef, OutboxPayload, OutboxTarget};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::time::Duration;

fn mcp_ok(v: Value) -> Value {
    let text = match v {
        Value::String(s) => s,
        other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
}

fn mcp_err(msg: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": msg }],
        "isError": true,
    })
}

fn str_arg<'a>(a: &'a Value, key: &str) -> Result<&'a str> {
    a[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Missing required parameter `{key}`"))
}

fn opt_str<'a>(a: &'a Value, key: &str) -> Option<&'a str> {
    a[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn opt_str_list(a: &Value, key: &str) -> Result<Option<Vec<String>>> {
    let Some(val) = a.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array() else {
        bail!("Parameter `{key}` must be an array of non-empty strings.");
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            bail!("Parameter `{key}` must contain only non-empty strings.");
        };
        if !out.iter().any(|existing: &String| existing == s) {
            out.push(s.to_string());
        }
    }
    if out.is_empty() {
        bail!("Parameter `{key}` must be a non-empty array of tool names.");
    }
    Ok(Some(out))
}

impl Engine {
    /// Entry point invoked by `yi-agentd`'s `bot_mcp` stdio proxy when a Bot or Task session calls an MCP tool.
    pub async fn mcp_call(&self, session_id: &str, server: &str, tool: &str, args: Value) -> Result<Value> {
        let res = match server {
            BOT_SERVER => {
                let bot = self
                    .store
                    .bots()?
                    .into_iter()
                    .find(|b| b.session.as_ref().is_some_and(|s| s.session_id == session_id))
                    .ok_or_else(|| anyhow!("No Bot is associated with session {session_id}"))?;
                self.bot_tool(&bot.config, tool, args).await
            }
            TASK_SERVER => {
                let task = self
                    .store
                    .task_by_session(session_id)?
                    .ok_or_else(|| anyhow!("No Task is associated with session {session_id}"))?;
                self.task_tool(task, tool, args).await
            }
            EXT_MCP_SERVER => {
                let (cfg, is_task, task_id) = self.resolve_mcp_caller(session_id)?;
                self.ext_mcp_tool(&cfg, is_task, task_id.as_deref(), tool, args).await
            }
            other => Err(anyhow!("Unknown bot MCP server: {other}")),
        };
        Ok(match res {
            Ok(v) => mcp_ok(v),
            Err(e) => mcp_err(format!("{e:#}")),
        })
    }

    pub(super) fn effective_policy(&self, bot_id: &str, base: PolicyDecision, allow_rule_override: bool) -> PolicyDecision {
        if !self.engine_turn(bot_id) {
            return PolicyDecision::Auto;
        }
        // Explicit Deny in BotConfig.policy must never be loosened by an L1 rule override.
        if base == PolicyDecision::Deny {
            return PolicyDecision::Deny;
        }
        if allow_rule_override {
            if let Some(rp) = self.bots.lock().unwrap().get(bot_id).and_then(|r| r.turn_rule_policy) {
                return rp;
            }
        }
        base
    }

    fn is_owner_dm(c: &BotConfig, ev: &crate::store::EventRow) -> bool {
        ev.channel_type.eq_ignore_ascii_case("dm")
            && (ev.sender_role.eq_ignore_ascii_case("owner") || c.is_owner_sender(&ev.connector_id, &ev.sender))
    }

    async fn bot_tool(&self, c: &BotConfig, tool: &str, args: Value) -> Result<Value> {
        if tool == "bot_guide" {
            let guides_ctx = self.connector_guides(c);
            if let Some(topic) = opt_str(&args, "topic") {
                return guides::render_bot_guide(topic, c, &guides_ctx);
            }
            let topics: Vec<String> = guides::bot_guide_topics(c, &guides_ctx)
                .into_iter()
                .map(|g| g.topic)
                .collect();
            return tools::render_bot_action_guide(opt_str(&args, "action"), opt_str(&args, "group"), &topics);
        }

        let (action, a) = tools::unwrap_bot_call(tool, args)?;
        if self.is_look_around_turn(&c.id) && !super::look_around::is_look_around_allowed_action(&action) {
            bail!("Look Around runs in hard read-only mode; action `{action}` is forbidden.");
        }
        match action.as_str() {
            "spawn_task" => self.execute_spawn_task(c, a, true).await,
            "attach" => self.bot_attach(c, &a).await,
            "send_task" => self.bot_send_task(c, &a).await,
            "accept_ready" => self.bot_accept_ready(c, &a).await,
            "task_status" => {
                let tid = str_arg(&a, "task_id")?;
                let t = self.store.task(tid)?;
                if t.bot_id != c.id {
                    bail!("Task not found: {tid}");
                }
                Ok(task_view(&t))
            }
            "list_tasks" => {
                let active_only = a["active_only"].as_bool().unwrap_or(false);
                let list: Vec<Value> = self
                    .store
                    .tasks(Some(&c.id), 100)?
                    .into_iter()
                    .filter(|t| !active_only || t.active() || t.state == TaskState::Ready)
                    .map(|t| task_view(&t))
                    .collect();
                Ok(json!({ "tasks": list }))
            }
            "stop_task" => {
                let tid = str_arg(&a, "task_id")?;
                let t = self.store.task(tid)?;
                if t.bot_id != c.id {
                    bail!("Task not found: {tid}");
                }
                if self.engine_turn(&c.id) {
                    if c.dry_run {
                        return Ok(json!({
                            "dryRun": true,
                            "wouldStop": tid,
                            "note": "Bot is in dryRun mode; recorded intent without stopping task."
                        }));
                    }
                    match self.effective_policy(&c.id, c.policy.spawn_mutate_task, true) {
                        PolicyDecision::Auto => {}
                        PolicyDecision::Deny => {
                            bail!("ActionPolicy denies `stop_task` on task `{tid}` in non-owner turns.");
                        }
                        PolicyDecision::Confirm => {
                            bail!(
                                "ActionPolicy requires owner confirmation before `stop_task` can stop task `{tid}` from a non-owner turn; call `ask_confirm` first."
                            );
                        }
                    }
                }
                self.stop_task(tid, Some(&c.id)).await?;
                Ok(json!({ "stopped": true, "taskId": tid }))
            }
            "close_task" => self.bot_close_task(c, &a).await,
            "cleanup_tasks" => self.bot_cleanup_tasks(c, &a).await,
            "ignore" => self.bot_ignore(c, &a),
            "reply" => self.bot_reply(c, &a).await,
            "send_message" => self.bot_send_message(c, &a).await,
            "ask_confirm" => self.bot_ask_confirm(c, &a).await,
            "notify_human" => {
                if self.engine_turn(&c.id) && c.dry_run {
                    return Ok(json!({
                        "dryRun": true,
                        "notified": false,
                        "note": "Bot is in dryRun mode; recorded intent without sending human alert."
                    }));
                }
                let text = str_arg(&a, "text")?;
                let task_id = opt_str(&a, "task_id");
                let urgency = opt_str(&a, "urgency").unwrap_or("normal");
                self.attention(&c.id, task_id, text, urgency);
                Ok(json!({ "notified": true }))
            }
            "read_event" => {
                let eid = str_arg(&a, "event_id")?;
                let ev = self.store.event(eid)?;
                if ev.bot_id != c.id {
                    bail!("Event not found: {eid}");
                }
                Ok(serde_json::to_value(ev)?)
            }
            "read_thread" => {
                let eid = str_arg(&a, "event_id")?;
                self.read_thread_for_event(&c.id, eid, opt_str(&a, "cursor")).await
            }
            "routine_done" => self.bot_routine_done(c, &a),
            "suggest" => self.bot_suggest(c, &a),
            "offer_connector" => self.bot_offer_connector(c, &a),
            "fetch_media" => self.bot_fetch_media(c, &a).await,
            "notes_read" => {
                let row = self.store.bot(&c.id)?;
                Ok(json!({ "notes": row.notes }))
            }
            "notes_write" => {
                if self.turn_trust(&c.id) != TurnTrust::Owner {
                    bail!("`notes_write` is only allowed when talking directly with the owner.");
                }
                let text = a["text"].as_str().unwrap_or("");
                if crate::memory_files::looks_like_secret(text) {
                    bail!("Refused to save secret-like value into Bot notes.");
                }
                self.store.set_notes(&c.id, text)?;
                self.changed();
                Ok(json!({ "saved": true, "chars": text.chars().count() }))
            }
            "memory_list" => {
                let scope = if a.get("scope").is_some_and(|v| !v.is_null()) {
                    Some(resolve_memory_scope(c, &a["scope"])?)
                } else {
                    None
                };
                let rows = self.store.memories(&c.id, scope.as_deref())?;
                let legacy_all = self.store.memories(&c.id, None).unwrap_or_default();
                let (_, mem_md) =
                    crate::memory_files::ensure_bot_files(&self.backend.data_dir(), c, &legacy_all)?;
                let parsed = crate::memory_files::parse_memory_lines(&mem_md);
                Ok(json!({
                    "memoryFile": crate::memory_files::bot_home_dir(&self.backend.data_dir(), c).join("MEMORY.md").display().to_string(),
                    "entries": parsed,
                    "memories": rows,
                }))
            }
            "memory_save" => {
                if self.engine_turn(&c.id) && c.dry_run {
                    return Ok(json!({
                        "dryRun": true,
                        "saved": false,
                        "note": "Bot is in dryRun mode; recorded intent without saving Bot memory."
                    }));
                }
                let content = str_arg(&a, "content")?;
                let scope = resolve_memory_scope(c, &a["scope"])?;
                let raw_kind = opt_str(&a, "kind");
                let id = opt_str(&a, "id");
                let trust = self.turn_trust(&c.id);
                let source = trust.memory_source();
                if crate::memory_files::looks_like_secret(content) {
                    bail!("Refused to save secret-like value into Bot memory.");
                }
                // Only Owner turns may save protected `rule` / `preference` / `decision` kinds.
                let kind = if trust == TurnTrust::Owner {
                    raw_kind
                } else {
                    match raw_kind.map(|k| k.to_ascii_lowercase()).as_deref() {
                        Some("lesson") => Some("lesson"),
                        _ => Some("fact"),
                    }
                };
                if scope.is_empty() {
                    let legacy = self.store.memories(&c.id, None).unwrap_or_default();
                    let prov = if trust == TurnTrust::Owner { None } else { Some(source) };
                    let bullet = crate::memory_files::format_memory_bullet(kind, content, prov);
                    let summary = format!("Saved memory: {}", truncate(content, 80));
                    let undo_id = {
                        let lock = crate::memory_files::bot_memory_lock(&c.id);
                        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let (_, existing) = crate::memory_files::ensure_bot_files_unlocked(
                            &self.backend.data_dir(),
                            c,
                            &legacy,
                        )?;
                        let next = crate::memory_files::prepend_memory_line(&existing, &bullet);
                        let undo_id = crate::memory_files::save_bot_file_unlocked(
                            &self.backend.data_dir(),
                            c,
                            "MEMORY.md",
                            &next,
                            "bot",
                            &summary,
                        )?;
                        // Update in-memory baseline/SHA atomically while holding `bot_memory_lock`.
                        self.mark_memory_updated(&c.id, &next);
                        undo_id
                    };
                    if let Ok(row) = self.store.bot(&c.id) {
                        if let Some(s) = row.session {
                            let _ = self.backend.emit_session_event(
                                &s.session_id,
                                yi_proto::EventBody::BotMemoryReceipt {
                                    bot_id: c.id.clone(),
                                    action: "saved".into(),
                                    summary: summary.clone(),
                                    undo_id: Some(undo_id.clone()),
                                    added: Some(1),
                                    removed: None,
                                    merged: None,
                                    archived: None,
                                },
                            );
                        }
                    }
                    self.changed();
                    Ok(json!({ "saved": true, "file": "MEMORY.md", "line": bullet, "undoId": undo_id }))
                } else {
                    if trust != TurnTrust::Owner {
                        if let Some(mid) = id {
                            let existing_owner = self
                                .store
                                .memories(&c.id, None)
                                .unwrap_or_default()
                                .into_iter()
                                .any(|m| m.id == mid && m.source == "owner");
                            if existing_owner {
                                bail!("Cannot overwrite an owner-authored workspace memory during a non-owner turn.");
                            }
                        }
                    }
                    let saved = self.store.save_memory(&c.id, id, &scope, content, source, now_ms())?;
                    self.changed();
                    Ok(serde_json::to_value(saved)?)
                }
            }
            "memory_forget" => {
                if self.turn_trust(&c.id) != TurnTrust::Owner {
                    bail!("`memory_forget` is only allowed when talking directly with the owner.");
                }
                let fact = str_arg(&a, "fact")?;
                let legacy = self.store.memories(&c.id, None).unwrap_or_default();
                let res = {
                    let lock = crate::memory_files::bot_memory_lock(&c.id);
                    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let (_, existing) =
                        crate::memory_files::ensure_bot_files_unlocked(&self.backend.data_dir(), c, &legacy)?;
                    let (next, removed) = crate::memory_files::remove_memory_fact(&existing, fact);
                    if removed.is_empty() {
                        None
                    } else {
                        let summary =
                            format!("Forgot {} memory line(s) matching \"{}\"", removed.len(), truncate(fact, 60));
                        let undo_id = crate::memory_files::save_bot_file_unlocked(
                            &self.backend.data_dir(),
                            c,
                            "MEMORY.md",
                            &next,
                            "bot",
                            &summary,
                        )?;
                        self.mark_memory_updated(&c.id, &next);
                        Some((removed, summary, undo_id))
                    }
                };
                let Some((removed, summary, undo_id)) = res else {
                    return Ok(json!({
                        "removed": 0,
                        "note": "No removable non-protected matching line found in MEMORY.md (protected rules/preferences must be edited by the owner directly)."
                    }));
                };
                if let Ok(row) = self.store.bot(&c.id) {
                    if let Some(s) = row.session {
                        let _ = self.backend.emit_session_event(
                            &s.session_id,
                            yi_proto::EventBody::BotMemoryReceipt {
                                bot_id: c.id.clone(),
                                action: "forgotten".into(),
                                summary: summary.clone(),
                                undo_id: Some(undo_id.clone()),
                                added: None,
                                removed: Some(removed.len() as u32),
                                merged: None,
                                archived: None,
                            },
                        );
                    }
                }
                self.changed();
                Ok(json!({ "removed": removed.len(), "lines": removed, "undoId": undo_id }))
            }
            "memory_delete" => {
                if self.turn_trust(&c.id) != TurnTrust::Owner {
                    bail!("`memory_delete` is only allowed when talking directly with the owner.");
                }
                if let Some(fact) = opt_str(&a, "fact") {
                    let legacy = self.store.memories(&c.id, None).unwrap_or_default();
                    let res = {
                        let lock = crate::memory_files::bot_memory_lock(&c.id);
                        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let (_, existing) =
                            crate::memory_files::ensure_bot_files_unlocked(&self.backend.data_dir(), c, &legacy)?;
                        let (next, removed) = crate::memory_files::remove_memory_fact(&existing, fact);
                        if removed.is_empty() {
                            None
                        } else {
                            let summary = format!("Forgot {} memory line(s)", removed.len());
                            let undo_id = crate::memory_files::save_bot_file_unlocked(
                                &self.backend.data_dir(),
                                c,
                                "MEMORY.md",
                                &next,
                                "bot",
                                &summary,
                            )?;
                            self.mark_memory_updated(&c.id, &next);
                            Some((removed, undo_id))
                        }
                    };
                    if let Some((removed, undo_id)) = res {
                        self.changed();
                        return Ok(json!({ "deleted": true, "removed": removed.len(), "undoId": undo_id }));
                    }
                }
                let id = str_arg(&a, "id")?;
                let deleted = self.store.delete_memory(&c.id, id)?;
                self.changed();
                Ok(json!({ "deleted": deleted, "id": id }))
            }
            "sop_get" => guides::render_sop_get(&c.sops, opt_str(&a, "id"), opt_str(&a, "reference")),
            "get_config" => Ok(serde_json::to_value(c)?),
            "update_config" => self.bot_update_config(c, &a).await,
            "test_rules" => self.run_test_rules(c, &a),
            "list_host_info" => Ok(serde_json::to_value(self.backend.host_info())?),
            "list_tools" | "list_agents" => {
                let info = self.backend.host_info();
                let supported = self.backend.mcp_supported_agents();
                Ok(json!({
                    "agents": info.agents,
                    "tools": info.tools,
                    "supportedAiAgents": supported,
                    "supportedAiTools": supported,
                }))
            }
            "list_models" => {
                let t = opt_str(&a, "agent").or_else(|| opt_str(&a, "tool")).ok_or_else(|| {
                    anyhow::anyhow!("Missing required parameter `agent` (or `tool`)")
                })?;
                self.rpc("agents.models", json!({ "agent": t, "tool": t })).await
            }
            "list_connectors" => Ok(self.bot_list_connectors_json(&c.id)),
            other => bail!("Unknown yi_bot action `{other}`. Call bot_guide() to inspect available actions."),
        }
    }

    fn validate_event_refs(&self, bot_id: &str, ids: &[String], enforce_turn_scope: bool, action: &str) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let allowed_events = if enforce_turn_scope {
            self.bots
                .lock()
                .unwrap()
                .get(bot_id)
                .map(|rt| rt.turn_events.clone())
                .unwrap_or_default()
        } else {
            vec![]
        };
        for eid in ids {
            let ev = self.store.event(eid)?;
            if ev.bot_id != bot_id {
                bail!("Event `{eid}` does not belong to this Bot.");
            }
            if enforce_turn_scope && !allowed_events.iter().any(|te| te == eid) {
                bail!(
                    "Event `{eid}` is outside the current turn's event scope and cannot be referenced by `{action}` in a non-owner turn."
                );
            }
        }
        Ok(())
    }

    pub(super) async fn execute_spawn_task(&self, c: &BotConfig, a: Value, enforce_policy: bool) -> Result<Value> {
        let title = truncate(str_arg(&a, "title")?, 80);
        let engine_turn = self.engine_turn(&c.id);
        let event_ids: Vec<String> = a["event_ids"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        self.validate_event_refs(&c.id, &event_ids, enforce_policy && engine_turn, "spawn_task")?;

        // Dry-run guard on external turns
        if c.dry_run && engine_turn && enforce_policy {
            for eid in &event_ids {
                if let Ok(mut ev) = self.store.event(eid) {
                    if ev.bot_id == c.id {
                        ev.disposition = EventDisposition::Observed;
                        ev.note = format!("dry-run: would spawn task \"{title}\"");
                        let _ = self.store.update_event(&ev);
                    }
                }
            }
            self.changed();
            return Ok(json!({
                "dryRun": true,
                "wouldSpawn": { "title": title, "args": a },
                "note": "Bot is in dryRun mode; recorded intent without launching a task."
            }));
        }

        // Daily task budget check
        if c.budget.tasks_per_day > 0 {
            let today = self.store.tasks_since(&c.id, local_midnight(0))?;
            if today >= c.budget.tasks_per_day {
                bail!(
                    "Daily task limit reached ({today}/{}). Notify the owner instead of spawning another task.",
                    c.budget.tasks_per_day
                );
            }
        }

        let (mode, host, workspace) = resolve_spawn_location(c, &a, engine_turn)?;
        if engine_turn {
            let allowed = self
                .bots
                .lock()
                .unwrap()
                .get(&c.id)
                .map(|r| r.turn_allowed_task_modes.clone())
                .unwrap_or_default();
            if !allowed.is_empty() && !allowed.iter().any(|m| m == &mode) {
                bail!(
                    "The matched L1 rule restricts task modes to [{}]; `{mode}` is not allowed in this turn.",
                    allowed.join(", ")
                );
            }
        }

        let want_cu = a["computer_use"].as_bool().unwrap_or(false);
        if want_cu && !c.task.computer_use {
            bail!("Computer use is disabled on this Bot (`task.computerUse` is false). Ask the owner to enable it.");
        }
        let want_browser = a["browser_use"].as_bool().unwrap_or(false);
        if want_browser && !c.task.browser_use {
            bail!("AI browser is disabled on this Bot (`task.browserUse` is false).");
        }

        let tool = opt_str(&a, "agent")
            .or_else(|| opt_str(&a, "tool"))
            .unwrap_or(&c.task.tool)
            .trim()
            .to_string();
        if !c.task_tools().contains(&tool.as_str()) {
            bail!(
                "Tool `{tool}` is not enabled for tasks on this Bot (allowed: {}).",
                c.task_tools().join(", ")
            );
        }
        let allowed_agents = self.backend.mcp_supported_agents();
        if !crate::config::is_valid_bot_agent_for(&tool, Some(&allowed_agents)) {
            return Err(yi_proto::AppError::coded(
                yi_proto::error_codes::UNSUPPORTED,
                "bots.taskToolUnsupported",
                format!("Tasks can only use AI agents that support MCP: {tool}"),
            )
            .param("tool", tool.as_str())
            .param("agent", tool.as_str())
            .into());
        }

        // ActionPolicy gate (auto / confirm / deny)
        if enforce_policy && engine_turn {
            let is_mutating = mode == "worktree" || want_cu;
            let (slot, base) = if is_mutating {
                ("spawnMutateTask", c.policy.spawn_mutate_task)
            } else {
                ("spawnReadonlyTask", c.policy.spawn_readonly_task)
            };
            match self.effective_policy(&c.id, base, true) {
                PolicyDecision::Auto => {}
                PolicyDecision::Deny => {
                    bail!("Bot ActionPolicy denies `{slot}` in external turns. Ask the owner or report findings instead.");
                }
                PolicyDecision::Confirm => {
                    let inter = self
                        .create_interaction(
                            c,
                            InteractionRow {
                                kind: "spawn_task".into(),
                                event_id: event_ids
                                    .first()
                                    .cloned()
                                    .or_else(|| self.single_turn_event_id(&c.id)),
                                title: format!("Start task: {title}"),
                                summary: format!(
                                    "Mode: {mode}{}{}{}",
                                    if workspace.is_empty() { String::new() } else { format!(" · Workspace: {workspace}") },
                                    if want_cu { " · Computer Use" } else { "" },
                                    if want_browser { " · AI Browser" } else { "" },
                                ),
                                details: opt_str(&a, "request")
                                    .or_else(|| opt_str(&a, "note"))
                                    .map(|s| truncate(s, 1200)),
                                payload: {
                                    // Strip `ack` from deferred spawn_task confirmations so approving a task card
                                    // can never silently bypass `replyExternal: deny/confirm` or `dryRun`.
                                    let mut safe_args = a.clone();
                                    if let Some(obj) = safe_args.as_object_mut() {
                                        obj.remove("ack");
                                    }
                                    json!({ "args": safe_args, "policySlot": slot })
                                },
                                allow_always: true,
                                ..Default::default()
                            },
                        )
                        .await?;
                    return Ok(json!({
                        "pendingConfirmation": true,
                        "interactionId": inter.id,
                        "note": "Waiting for owner confirmation to start this task. Do not retry."
                    }));
                }
            }
        }

        let task_id = short_id("t");
        // Gather validated source events and mark them Spawned + linked to `task_id`.
        let mut events = vec![];
        let mut threads = vec![];
        for eid in &event_ids {
            let mut ev = self.store.event(eid)?;
            if ev.bot_id != c.id {
                bail!("Event {eid} does not belong to this Bot.");
            }
            if !ev.thread.is_empty() && !threads.contains(&ev.thread) {
                threads.push(ev.thread.clone());
            }
            ev.disposition = EventDisposition::Spawned;
            ev.task_id = Some(task_id.clone());
            events.push(ev);
        }

        let sop_ref = opt_str(&a, "sop").and_then(|q| c.find_sop(q)).filter(|s| s.enabled);
        let cwd = if mode == "scratch" {
            scratch_dir(&self.backend.data_dir(), &c.id, &task_id)
        } else {
            workspace.clone()
        };

        // Evaluate `ack` policy independently of `enforce_policy` so deferred card approvals cannot
        // bypass `dryRun` or `replyExternal: deny/confirm`.
        let requested_ack = opt_str(&a, "ack");
        let ack_allowed = match (requested_ack, events.first()) {
            (Some(_), Some(ev)) => {
                if c.dry_run {
                    false
                } else if enforce_policy && !engine_turn {
                    true
                } else {
                    let base = if Self::is_owner_dm(c, ev) {
                        c.policy.reply_owner
                    } else {
                        c.policy.reply_external
                    };
                    if enforce_policy {
                        self.effective_policy(&c.id, base, true) == PolicyDecision::Auto
                    } else {
                        base == PolicyDecision::Auto
                    }
                }
            }
            _ => false,
        };
        let effective_ack = if ack_allowed { requested_ack } else { None };

        let mut spec = json!({
            "mode": mode,
            "tool": tool,
            "model": opt_str(&a, "model").map(str::to_string).or_else(|| c.task.model.clone()),
            "effort": c.task.effort,
            "accountId": c.task.account_id,
            "request": opt_str(&a, "request"),
            "note": opt_str(&a, "note"),
            "ack": effective_ack,
            "branchSlug": opt_str(&a, "branch_slug"),
            "computerUse": want_cu,
            "browserUse": want_browser,
        });
        if let Some(sop) = sop_ref {
            spec["sop"] = json!(sop.id);
            spec["sopName"] = json!(sop.name);
        }

        let t = TaskRow {
            id: task_id.clone(),
            bot_id: c.id.clone(),
            host,
            session_id: None,
            state: TaskState::Queued,
            title: title.clone(),
            event_ids: events.iter().map(|e| e.id.clone()).collect(),
            threads,
            cwd,
            workspace,
            worktree: None,
            spec,
            last_report: None,
            hold: false,
            manual: false,
            created_at: now_ms(),
            started_at: None,
            ended_at: None,
            cleaned_at: None,
        };

        let ack_outbox = effective_ack
            .and_then(|txt| events.first().and_then(|ev| self.ack_row(&t, ev, txt)));

        self.store.spawn(&t, &events, ack_outbox.as_ref())?;
        if let Some(ref ack) = ack_outbox {
            self.flush_connector_outbox(&ack.connector_id).await;
        }
        let state = self.try_start(&task_id).await?;
        let fresh = self.store.task(&task_id)?;
        let mut resp = json!({
            "taskId": fresh.id,
            "state": state,
            "mode": fresh.mode(),
            "sessionId": fresh.session_id,
            "cwd": fresh.cwd,
        });
        if requested_ack.is_some() && ack_outbox.is_none() {
            resp["ackSkipped"] = json!("Outbound ack suppressed by ActionPolicy, dryRun, or missing outbox:write binding");
        }
        Ok(resp)
    }

    fn enforce_external_task_steer(&self, c: &BotConfig, t: &TaskRow, op: &str) -> Result<Option<Value>> {
        if !self.engine_turn(&c.id) {
            return Ok(None);
        }
        if c.dry_run {
            return Ok(Some(json!({
                "dryRun": true,
                "wouldSteer": { "op": op, "taskId": t.id },
                "note": "Bot is in dryRun mode; recorded intent without steering an active task."
            })));
        }
        // Allow genuine SOP review turns to send review feedback (`send_task` only, never `attach`)
        // back to the specific task they are reviewing.
        let is_review_turn_for_task = op == "send_task" && {
            let bots = self.bots.lock().unwrap();
            bots.get(&c.id).is_some_and(|rt| {
                rt.turn_trust >= TurnTrust::TaskReport && rt.turn_reviewing.iter().any(|id| id == &t.id)
            })
        };
        if is_review_turn_for_task {
            return Ok(None);
        }
        let allowed = self
            .bots
            .lock()
            .unwrap()
            .get(&c.id)
            .map(|r| r.turn_allowed_task_modes.clone())
            .unwrap_or_default();
        if !allowed.is_empty() && !allowed.iter().any(|m| m == t.mode()) {
            bail!(
                "The matched L1 rule restricts task modes to [{}]; steering a `{}` task is not allowed in this turn.",
                allowed.join(", "),
                t.mode()
            );
        }
        let mutating = t.mode() == "worktree"
            || super::helpers::task_uses_computer(t)
            || t.spec["adopted"].as_bool() == Some(true);
        let base = if mutating {
            c.policy.spawn_mutate_task
        } else {
            c.policy.spawn_readonly_task
        };
        match self.effective_policy(&c.id, base, true) {
            PolicyDecision::Auto => Ok(None),
            PolicyDecision::Deny => {
                bail!("ActionPolicy denies `{op}` on task `{}` in external turns.", t.id);
            }
            PolicyDecision::Confirm => {
                bail!(
                    "ActionPolicy requires owner confirmation before `{op}` can steer task `{}` from an external turn; call `ask_confirm` first.",
                    t.id
                );
            }
        }
    }

    async fn bot_attach(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let eid = str_arg(a, "event_id")?;
        let tid = str_arg(a, "task_id")?;
        let mut ev = self.store.event(eid)?;
        if ev.bot_id != c.id {
            bail!("Event not found: {eid}");
        }
        let existing = self.store.task(tid)?;
        if existing.bot_id != c.id {
            bail!("Task not found: {tid}");
        }
        if !existing.state.accepts_messages() {
            bail!("Task {tid} is already ended ({})", existing.state);
        }
        if existing.manual {
            bail!("Owner has taken over task {tid} manually; do not attach external events to it.");
        }
        if let Some(dry) = self.enforce_external_task_steer(c, &existing, "attach")? {
            return Ok(dry);
        }
        ev.disposition = EventDisposition::Attached;
        ev.task_id = Some(tid.to_string());
        let mut t = self.store.attach_event_to_task(&ev, tid)?;
        if !t.manual && t.session_id.is_some() {
            let msg = super::helpers::follow_up(&ev, &self.connector_label(&ev.connector_id));
            let _ = self.send_to_task(&mut t, msg).await;
        }
        self.changed();
        Ok(json!({ "attached": true, "taskId": tid, "eventId": eid }))
    }

    async fn bot_send_task(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let tid = str_arg(a, "task_id")?;
        let text = str_arg(a, "text")?;
        let mut t = self.store.task(tid)?;
        if t.bot_id != c.id {
            bail!("Task not found: {tid}");
        }
        if !t.state.accepts_messages() {
            bail!("Task {tid} is already ended ({})", t.state);
        }
        if t.manual {
            bail!("Owner has taken over task {tid} manually; do not send messages to it.");
        }
        if opt_str(a, "mode") == Some("worktree") {
            let engine_turn = self.engine_turn(&c.id);
            if c.dry_run && engine_turn {
                return Ok(json!({
                    "dryRun": true,
                    "wouldUpgrade": { "taskId": t.id, "mode": "worktree", "text": text },
                    "note": "Bot is in dryRun mode; recorded intent without upgrading task to worktree."
                }));
            }
            if engine_turn {
                let allowed = self
                    .bots
                    .lock()
                    .unwrap()
                    .get(&c.id)
                    .map(|r| r.turn_allowed_task_modes.clone())
                    .unwrap_or_default();
                if !allowed.is_empty() && !allowed.iter().any(|m| m == "worktree") {
                    bail!(
                        "The matched L1 rule restricts task modes to [{}]; `worktree` is not allowed in this turn.",
                        allowed.join(", ")
                    );
                }
                match self.effective_policy(&c.id, c.policy.spawn_mutate_task, true) {
                    PolicyDecision::Auto => {}
                    PolicyDecision::Deny => {
                        bail!("ActionPolicy denies upgrading to a mutating worktree task in external turns.");
                    }
                    PolicyDecision::Confirm => {
                        let inter = self
                            .create_interaction(
                                c,
                                InteractionRow {
                                    kind: "upgrade_worktree".into(),
                                    event_id: self.single_turn_event_id(&c.id),
                                    task_id: Some(t.id.clone()),
                                    title: format!("Upgrade \"{}\" to worktree", t.title),
                                    summary: truncate(text, 240),
                                    details: Some(truncate(text, 1200)),
                                    allow_always: true,
                                    payload: json!({
                                        "policySlot": "spawnMutateTask",
                                        "taskId": t.id,
                                        "text": text,
                                    }),
                                    ..Default::default()
                                },
                            )
                            .await?;
                        return Ok(json!({
                            "pendingConfirmation": true,
                            "interactionId": inter.id,
                            "note": "Waiting for owner confirmation before upgrading this task to worktree mode."
                        }));
                    }
                }
            }
            return self.upgrade_task_to_worktree(c, &mut t, text).await;
        }

        if let Some(dry) = self.enforce_external_task_steer(c, &t, "send_task")? {
            return Ok(dry);
        }

        if t.state == TaskState::Reviewing {
            let prev_count = t.spec["reviewCount"].as_u64().unwrap_or(0) as u32;
            if prev_count >= MAX_SOP_REVIEWS {
                self.promote_reviewing_to_ready(
                    &t.id,
                    false,
                    Some("Auto-promoted after max SOP review cycles"),
                )
                .await?;
                return Ok(json!({
                    "promotedToReady": true,
                    "notified": false,
                    "note": "Max SOP review rounds reached; promoted to ready silently. Call `notify_human` or `ask_confirm` if owner attention is needed."
                }));
            }
            let _ = self.store.update_task(&t.id, |fresh| {
                fresh.spec["reviewCount"] = json!(prev_count + 1);
                Ok(Some(()))
            });
            self.bots
                .lock()
                .unwrap()
                .entry(c.id.clone())
                .or_default()
                .turn_reviewing
                .retain(|id| id != &t.id);
        }

        self.send_to_task(&mut t, format!("<bot-message>\n{text}\n</bot-message>"))
            .await?;
        Ok(json!({ "sent": true, "taskId": tid }))
    }

    async fn bot_accept_ready(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let tid = str_arg(a, "task_id")?;
        let t = self.store.task(tid)?;
        if t.bot_id != c.id {
            bail!("Task not found: {tid}");
        }
        if self.engine_turn(&c.id) {
            if c.dry_run {
                return Ok(json!({
                    "dryRun": true,
                    "wouldAcceptReady": tid,
                    "note": "Bot is in dryRun mode; recorded intent without promoting task."
                }));
            }
            let allowed_review = {
                let bots = self.bots.lock().unwrap();
                bots.get(&c.id).is_some_and(|rt| {
                    rt.turn_trust >= TurnTrust::TaskReport && rt.turn_reviewing.iter().any(|id| id == tid)
                })
            };
            if !allowed_review {
                bail!("`accept_ready` is only allowed during owner turns or the task's own SOP review turn.");
            }
        }
        if t.state != TaskState::Reviewing {
            bail!("Task {tid} is not in reviewing state (current: {})", t.state);
        }
        let notify = a["notify"].as_bool().unwrap_or(false);
        let summary = opt_str(a, "summary");
        self.bots
            .lock()
            .unwrap()
            .entry(c.id.clone())
            .or_default()
            .turn_reviewing
            .retain(|id| id != tid);
        self.promote_reviewing_to_ready(tid, notify, summary).await?;
        Ok(json!({ "ready": true, "taskId": tid, "notified": notify }))
    }

    async fn bot_close_task(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let tid = str_arg(a, "task_id")?;
        let result = str_arg(a, "result")?;
        let summary = str_arg(a, "summary")?;
        let next_state = match result {
            "done" => TaskState::Done,
            "failed" => TaskState::Failed,
            other => bail!("Invalid result `{other}`; expected done or failed"),
        };
        let t = self.store.task(tid)?;
        if t.bot_id != c.id {
            bail!("Task not found: {tid}");
        }
        if self.engine_turn(&c.id) {
            if c.dry_run {
                return Ok(json!({
                    "dryRun": true,
                    "wouldClose": { "taskId": tid, "result": result },
                    "note": "Bot is in dryRun mode; recorded intent without closing task."
                }));
            }
            let is_review_turn_for_task = {
                let bots = self.bots.lock().unwrap();
                bots.get(&c.id).is_some_and(|rt| {
                    rt.turn_trust >= TurnTrust::TaskReport && rt.turn_reviewing.iter().any(|id| id == tid)
                })
            };
            if !is_review_turn_for_task {
                match self.effective_policy(&c.id, c.policy.spawn_mutate_task, true) {
                    PolicyDecision::Auto => {}
                    PolicyDecision::Deny => {
                        bail!("ActionPolicy denies `close_task` on task `{tid}` in non-owner turns.");
                    }
                    PolicyDecision::Confirm => {
                        bail!(
                            "ActionPolicy requires owner confirmation before `close_task` can close task `{tid}` from a non-owner turn; call `ask_confirm` first."
                        );
                    }
                }
            }
        }
        if t.manual {
            bail!("Owner has taken over task {tid} manually; do not close it.");
        }
        if !t.state.can_bot_close() {
            bail!("Task {tid} cannot be closed from state {}", t.state);
        }
        if let Some(sid) = t.session_id.as_deref() {
            let _ = self.rpc("session.interrupt", json!({ "sessionId": sid })).await;
        }
        let summary_owned = summary.to_string();
        self.store.update_task(tid, |fresh| {
            fresh.state = next_state;
            fresh.ended_at = Some(now_ms());
            fresh.last_report = Some(json!({
                "state": result,
                "summary": truncate(&summary_owned, 1200),
                "at": now_ms(),
            }));
            Ok(Some(()))
        })?;
        self.store.resolve_attention(None, Some(tid), now_ms())?;
        if next_state == TaskState::Done {
            self.settle_task_interactions(
                tid,
                &["task_ready"],
                "allow_once",
                "bot",
                "Closed as done by Bot",
                Some(summary),
            )
            .await;
            self.settle_task_interactions(
                tid,
                &["task_decision"],
                "superseded",
                "bot",
                "Closed as done by Bot",
                Some(summary),
            )
            .await;
        } else {
            self.settle_task_interactions(
                tid,
                super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                "superseded",
                "bot",
                "Closed as failed by Bot",
                Some(summary),
            )
            .await;
        }
        self.journal_task_completion(&c.id, tid, result, &t.title, summary);
        self.release_task_desktop(&t).await;
        self.push_bot_bindings_updated(&c.id);
        self.start_queued(&c.id).await;
        self.changed();
        Ok(json!({ "closed": true, "taskId": tid, "state": next_state }))
    }

    async fn bot_cleanup_tasks(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        if self.turn_trust(&c.id) != TurnTrust::Owner {
            bail!("`cleanup_tasks` is only allowed in direct owner turns.");
        }
        let task_ids = super::tasks::parse_task_ids_param(a, "task_ids")?;
        let include_failed = super::helpers::opt_bool(a, "include_failed", true)?;
        let recheck_kept_worktrees = super::helpers::opt_bool(a, "recheck_kept_worktrees", false)?;
        let delete_records = super::helpers::opt_bool(a, "delete_records", false)?;
        let dry_run = super::helpers::opt_bool(a, "dry_run", false)?;
        self.cleanup_ended_tasks_batch(
            &c.id,
            task_ids,
            include_failed,
            recheck_kept_worktrees,
            delete_records,
            dry_run,
            "bot (owner turn)",
        )
        .await
    }

    fn bot_ignore(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let reason = str_arg(a, "reason")?;
        let ids: Vec<&str> = a["event_ids"]
            .as_array()
            .ok_or_else(|| anyhow!("Missing `event_ids` array"))?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if self.engine_turn(&c.id) {
            if c.dry_run {
                return Ok(json!({
                    "dryRun": true,
                    "ignored": 0,
                    "wouldIgnore": ids,
                    "note": "Bot is in dryRun mode; recorded intent without modifying event dispositions."
                }));
            }
            let allowed_events = self
                .bots
                .lock()
                .unwrap()
                .get(&c.id)
                .map(|rt| rt.turn_events.clone())
                .unwrap_or_default();
            if let Some(outside) = ids.iter().find(|id| !allowed_events.iter().any(|te| te == *id)) {
                bail!("Event `{outside}` is outside the current turn's event scope and cannot be ignored in a non-owner turn.");
            }
        }
        let mut count = 0;
        for id in &ids {
            if let Ok(mut ev) = self.store.event(id) {
                if ev.bot_id == c.id {
                    ev.disposition = EventDisposition::Ignored;
                    ev.note = truncate(reason, 200);
                    self.store.update_event(&ev)?;
                    count += 1;
                }
            }
        }
        self.finalize_stream_if_event_matches(&c.id, &ids, "Ignored");
        self.changed();
        Ok(json!({ "ignored": count }))
    }

    fn parse_and_validate_attachments(
        &self,
        c: &BotConfig,
        connector_id: &str,
        a: &Value,
        restrict_to_turn_workspaces: bool,
    ) -> Result<Vec<super::media_guard::ValidatedAttachment>> {
        let Some(raw_arr) = a.get("attachments").and_then(Value::as_array) else {
            return Ok(vec![]);
        };
        if raw_arr.is_empty() {
            return Ok(vec![]);
        }
        if raw_arr.len() > super::media_guard::MAX_ATTACHMENTS_PER_MESSAGE {
            bail!(
                "At most {} attachments are allowed per message.",
                super::media_guard::MAX_ATTACHMENTS_PER_MESSAGE
            );
        }
        let (allowed_roots, allowed_subroots) =
            self.allowed_media_roots_for_bot(c, connector_id, restrict_to_turn_workspaces);
        let data_dir = self.backend.data_dir();
        let mut out = Vec::with_capacity(raw_arr.len());
        for item in raw_arr {
            let path = item["path"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Each attachment requires a non-empty `path`"))?;
            let name = item["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let kind = item["kind"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let validated = super::media_guard::validate_local_file(
                path,
                &data_dir,
                &allowed_roots,
                &allowed_subroots,
                kind,
                name,
                super::media_guard::DEFAULT_MAX_IMAGE_BYTES,
                super::media_guard::DEFAULT_MAX_FILE_BYTES,
            )?;
            out.push(validated);
        }
        Ok(out)
    }

    async fn bot_reply(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let eid = str_arg(a, "event_id")?;
        let text = str_arg(a, "text")?;
        let format = opt_str(a, "format").unwrap_or("plain");
        let ev = self.store.event(eid)?;
        if ev.bot_id != c.id {
            bail!("Event not found: {eid}");
        }
        let binding = self.store.binding(&ev.connector_id, &c.id)?;
        let Some(b) = binding else {
            bail!("Connector `{}` is not bound to this Bot for outbound replies.", ev.connector_id);
        };
        if !b.enabled || !b.scopes.iter().any(|s| s == "outbox:write") {
            bail!("Binding for `{}` does not grant `outbox:write` scope.", ev.connector_id);
        }

        let is_owner_reply = Self::is_owner_dm(c, &ev);
        let validated_atts =
            self.parse_and_validate_attachments(c, &ev.connector_id, a, self.engine_turn(&c.id))?;
        let has_atts = !validated_atts.is_empty();

        if c.dry_run && self.engine_turn(&c.id) {
            let mut updated = ev.clone();
            updated.disposition = EventDisposition::Observed;
            updated.note = format!("dry-run: would reply ({})", truncate(text, 120));
            let _ = self.store.update_event(&updated);
            self.changed();
            return Ok(json!({
                "dryRun": true,
                "wouldReply": {
                    "connectorId": ev.connector_id,
                    "threadId": ev.thread,
                    "text": text,
                    "attachments": validated_atts,
                }
            }));
        }

        let (slot, base) = if is_owner_reply {
            ("replyOwner", c.policy.reply_owner)
        } else {
            ("replyExternal", c.policy.reply_external)
        };
        let force_att_confirm =
            has_atts && self.engine_turn(&c.id) && self.turn_trust(&c.id) == TurnTrust::External && !is_owner_reply;
        let eff = match self.effective_policy(&c.id, base, !force_att_confirm) {
            PolicyDecision::Deny => PolicyDecision::Deny,
            _ if force_att_confirm => PolicyDecision::Confirm,
            other => other,
        };
        match eff {
            PolicyDecision::Auto => {}
            PolicyDecision::Deny => {
                bail!("ActionPolicy denies `{slot}` in external turns.");
            }
            PolicyDecision::Confirm => {
                let target_label = if ev.channel_name.is_empty() {
                    ev.thread.clone()
                } else {
                    ev.channel_name.clone()
                };
                let mut details = text.to_string();
                if has_atts {
                    details.push_str("\n\nAttachments:\n");
                    for att in &validated_atts {
                        details.push_str(&att.summary_line());
                        details.push('\n');
                    }
                }
                let inter = self
                    .create_interaction(
                        c,
                        InteractionRow {
                            kind: "reply".into(),
                            event_id: Some(ev.id.clone()),
                            title: format!("Reply on {} ({target_label})", self.connector_label(&ev.connector_id)),
                            summary: truncate(text, 300),
                            details: Some(details),
                            payload: json!({
                                "connectorId": ev.connector_id,
                                "threadId": ev.thread,
                                "channelId": (!ev.channel_id.is_empty()).then_some(&ev.channel_id),
                                "replyToId": ev.event_key,
                                "text": text,
                                "format": format,
                                "attachments": validated_atts,
                                "policySlot": slot,
                            }),
                            allow_edit: true,
                            allow_always: !force_att_confirm,
                            ..Default::default()
                        },
                    )
                    .await?;
                return Ok(json!({
                    "pendingConfirmation": true,
                    "interactionId": inter.id,
                    "note": "Reply queued for owner confirmation (editable). Do not resend."
                }));
            }
        }

        let stream_meta = self
            .consume_stream_for_reply(&c.id, &ev.id)
            .unwrap_or_else(|| json!({}));
        let wire_atts: Vec<crate::ycp::protocol::Attachment> = validated_atts
            .iter()
            .map(super::media_guard::ValidatedAttachment::into_wire_attachment)
            .collect();
        if has_atts {
            for att in &validated_atts {
                eprintln!(
                    "[bot media] reply bot={} conn={} target={} file={} bytes={} sha256={} trust={:?}",
                    c.id,
                    ev.connector_id,
                    ev.thread,
                    att.name,
                    att.size_bytes,
                    &att.sha256[..8.min(att.sha256.len())],
                    self.turn_trust(&c.id),
                );
            }
        }
        let row = self
            .enqueue_outbox(OutboxRow {
                id: short_id("ob"),
                idempotency_key: format!("reply:{}:{}", ev.id, short_id("k")),
                connector_id: ev.connector_id.clone(),
                bot_id: Some(c.id.clone()),
                binding_id: Some(b.id),
                action: "reply".into(),
                target: OutboxTarget {
                    thread_id: Some(ev.thread.clone()),
                    channel_id: (!ev.channel_id.is_empty()).then(|| ev.channel_id.clone()),
                    reply_to_id: Some(ev.event_key.clone()),
                    external_message_id: None,
                },
                payload: OutboxPayload {
                    text: text.to_string(),
                    format: format.to_string(),
                    interaction: None,
                    attachments: wire_atts,
                    meta: stream_meta,
                },
                ..Default::default()
            })
            .await;
        if self
            .store
            .transition_event_disposition(
                &c.id,
                &ev.id,
                EventDisposition::Queued,
                EventDisposition::Delivered,
                Some("replied"),
            )
            .unwrap_or(false)
        {
            self.changed();
        }
        Ok(json!({ "queued": true, "outboxId": row.id, "state": row.state }))
    }

    async fn bot_send_message(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let cid = str_arg(a, "connector_id")?;
        let text = str_arg(a, "text")?;
        let format = opt_str(a, "format").unwrap_or("plain");
        let channel_id = opt_str(a, "channel_id").map(str::to_string);
        let thread_id = opt_str(a, "thread_id").map(str::to_string);
        let Some(b) = self.store.binding(cid, &c.id)? else {
            bail!("Connector `{cid}` is not bound to this Bot.");
        };
        if !b.enabled || !b.scopes.iter().any(|s| s == "outbox:write") {
            bail!("Binding for `{cid}` does not grant `outbox:write` scope.");
        }

        let validated_atts =
            self.parse_and_validate_attachments(c, cid, a, self.engine_turn(&c.id))?;
        let has_atts = !validated_atts.is_empty();

        if c.dry_run && self.engine_turn(&c.id) {
            return Ok(json!({
                "dryRun": true,
                "wouldSend": {
                    "connectorId": cid,
                    "channelId": channel_id,
                    "threadId": thread_id,
                    "text": text,
                    "attachments": validated_atts,
                }
            }));
        }

        let has_target = channel_id.is_some() || thread_id.is_some();
        let is_owner_target = has_target
            && channel_id
                .as_deref()
                .map_or(true, |ch| c.is_owner_sender(cid, ch))
            && thread_id
                .as_deref()
                .map_or(true, |th| c.is_owner_sender(cid, th));
        let force_att_confirm =
            has_atts && self.engine_turn(&c.id) && self.turn_trust(&c.id) == TurnTrust::External && !is_owner_target;
        let eff = match self.effective_policy(&c.id, c.policy.send_external, !force_att_confirm) {
            PolicyDecision::Deny => PolicyDecision::Deny,
            _ if force_att_confirm => PolicyDecision::Confirm,
            other => other,
        };
        match eff {
            PolicyDecision::Auto => {}
            PolicyDecision::Deny => bail!("ActionPolicy denies `sendExternal` in external turns."),
            PolicyDecision::Confirm => {
                let mut details = text.to_string();
                if has_atts {
                    details.push_str("\n\nAttachments:\n");
                    for att in &validated_atts {
                        details.push_str(&att.summary_line());
                        details.push('\n');
                    }
                }
                let inter = self
                    .create_interaction(
                        c,
                        InteractionRow {
                            kind: "send".into(),
                            event_id: self.single_turn_event_id(&c.id),
                            title: format!("Send message via {}", self.connector_label(cid)),
                            summary: truncate(text, 300),
                            details: Some(details),
                            payload: json!({
                                "connectorId": cid,
                                "channelId": channel_id,
                                "threadId": thread_id,
                                "text": text,
                                "format": format,
                                "attachments": validated_atts,
                                "policySlot": "sendExternal",
                            }),
                            allow_edit: true,
                            allow_always: !force_att_confirm,
                            ..Default::default()
                        },
                    )
                    .await?;
                return Ok(json!({
                    "pendingConfirmation": true,
                    "interactionId": inter.id,
                    "note": "Message queued for owner confirmation. Do not resend."
                }));
            }
        }

        let wire_atts: Vec<crate::ycp::protocol::Attachment> = validated_atts
            .iter()
            .map(super::media_guard::ValidatedAttachment::into_wire_attachment)
            .collect();
        if has_atts {
            for att in &validated_atts {
                eprintln!(
                    "[bot media] send bot={} conn={} target={:?} file={} bytes={} sha256={} trust={:?}",
                    c.id,
                    cid,
                    channel_id.as_deref().or(thread_id.as_deref()),
                    att.name,
                    att.size_bytes,
                    &att.sha256[..8.min(att.sha256.len())],
                    self.turn_trust(&c.id),
                );
            }
        }
        let row = self
            .enqueue_outbox(OutboxRow {
                id: short_id("ob"),
                idempotency_key: format!("send:{cid}:{}", short_id("k")),
                connector_id: cid.into(),
                bot_id: Some(c.id.clone()),
                binding_id: Some(b.id),
                action: "send".into(),
                target: OutboxTarget {
                    thread_id,
                    channel_id,
                    reply_to_id: None,
                    external_message_id: None,
                },
                payload: OutboxPayload {
                    text: text.to_string(),
                    format: format.to_string(),
                    interaction: None,
                    attachments: wire_atts,
                    meta: json!({}),
                },
                ..Default::default()
            })
            .await;
        if let Some(eid) = self.single_turn_event_id(&c.id) {
            if self
                .store
                .transition_event_disposition(
                    &c.id,
                    &eid,
                    EventDisposition::Queued,
                    EventDisposition::Delivered,
                    Some("sent"),
                )
                .unwrap_or(false)
            {
                self.changed();
            }
        }
        Ok(json!({ "queued": true, "outboxId": row.id, "state": row.state }))
    }

    async fn bot_ask_confirm(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let title = truncate(str_arg(a, "title")?, 120);
        let summary = truncate(str_arg(a, "summary")?, 600);
        if self.engine_turn(&c.id) && c.dry_run {
            return Ok(json!({
                "dryRun": true,
                "wouldAskConfirm": { "title": title, "summary": summary },
                "note": "Bot is in dryRun mode; recorded intent without sending confirmation card."
            }));
        }
        let details = opt_str(a, "details").map(|s| truncate(s, 2000));
        let event_id = if let Some(explicit) = opt_str(a, "event_id") {
            let eid = explicit.to_string();
            self.validate_event_refs(&c.id, std::slice::from_ref(&eid), self.engine_turn(&c.id), "ask_confirm")?;
            Some(eid)
        } else {
            self.single_turn_event_id(&c.id)
        };
        let task_id = if let Some(tid) = opt_str(a, "task_id") {
            let t = self
                .store
                .task(tid)
                .map_err(|_| anyhow!("Task not found: {tid}"))?;
            if t.bot_id != c.id {
                bail!("Task `{tid}` does not belong to this Bot.");
            }
            Some(tid.to_string())
        } else {
            None
        };
        let options: Vec<InteractionOption> = a["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| {
                        let id = o["id"].as_str()?.trim();
                        let label = o["label"].as_str()?.trim();
                        if id.is_empty() || label.is_empty() {
                            return None;
                        }
                        let style = o["style"].as_str().unwrap_or("default").to_string();
                        Some(InteractionOption {
                            id: id.into(),
                            label: label.into(),
                            style,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let inter = self
            .create_interaction(
                c,
                InteractionRow {
                    kind: "confirm".into(),
                    event_id,
                    task_id,
                    title,
                    summary,
                    details,
                    options,
                    allow_edit: false,
                    allow_always: false,
                    payload: json!({}),
                    ..Default::default()
                },
            )
            .await?;
        Ok(json!({
            "interactionId": inter.id,
            "state": inter.state,
            "note": "Confirmation sent to the owner (App and external notify channels). Wait for the resolved <interaction> message."
        }))
    }

    fn bot_routine_done(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let rid = str_arg(a, "run_id")?;
        let result = str_arg(a, "result")?;
        if !matches!(result, "done" | "nothing" | "failed") {
            bail!("Invalid routine result `{result}`; expected done, nothing, or failed.");
        }
        if self.engine_turn(&c.id) {
            if c.dry_run {
                return Ok(json!({
                    "dryRun": true,
                    "ok": false,
                    "runId": rid,
                    "note": "Bot is in dryRun mode; recorded intent without updating routine run."
                }));
            }
            let in_turn = self
                .bots
                .lock()
                .unwrap()
                .get(&c.id)
                .is_some_and(|rt| rt.turn_runs.iter().any(|r| r == rid));
            if !in_turn {
                bail!("Routine run `{rid}` does not belong to the current turn.");
            }
        }
        let mut run = self.store.run(rid)?;
        if run.bot_id != c.id {
            bail!("Routine run not found: {rid}");
        }
        run.state = result.into();
        run.summary = opt_str(a, "summary").map(|s| truncate(s, 500)).unwrap_or_default();
        run.ended_at = Some(now_ms());
        self.store.save_run(&run)?;
        self.changed();
        Ok(json!({ "ok": true, "runId": rid, "state": result }))
    }

    fn resolve_mcp_caller(&self, session_id: &str) -> Result<(BotConfig, bool, Option<String>)> {
        if let Some(bot) = self
            .store
            .bots()?
            .into_iter()
            .find(|b| b.session.as_ref().is_some_and(|s| s.session_id == session_id))
        {
            return Ok((bot.config, false, None));
        }
        if let Some(task) = self.store.task_by_session(session_id)? {
            let bot = self.store.bot(&task.bot_id)?;
            return Ok((bot.config, true, Some(task.id)));
        }
        bail!("No Bot or Task session is associated with {session_id}");
    }

    pub(super) fn connector_allow_stdio_mcp(&self, connector_id: &str) -> bool {
        let is_stdio_live = self
            .ycp
            .live_of(connector_id)
            .is_some_and(|live| live.transport == "stdio");
        self.store
            .external_connector(connector_id)
            .map(|r| {
                (is_stdio_live && r.mode == "managed")
                    || r.config.get("allowStdioMcp").and_then(Value::as_bool).unwrap_or(false)
            })
            .unwrap_or(false)
    }

    pub(super) fn exposed_mcp_servers(&self, bot_id: &str, is_task: bool) -> Result<Vec<(String, String, bool, McpServerRef)>> {
        let mut out = vec![];
        for b in self.store.bindings_for_bot(bot_id)? {
            if !b.enabled || !b.scopes.iter().any(|s| s == "mcp:expose") {
                continue;
            }
            let Ok(ext_row) = self.store.external_connector(&b.connector_id) else {
                continue;
            };
            if !ext_row.enabled {
                continue;
            }
            let Some(live) = self.ycp.live_of(&b.connector_id) else {
                continue;
            };
            let cname = ext_row.name;
            let allow_stdio = (live.transport == "stdio" && ext_row.mode == "managed")
                || ext_row.config.get("allowStdioMcp").and_then(Value::as_bool).unwrap_or(false);
            for srv in live.mcp_servers_snapshot() {
                if srv.allows_role(is_task) {
                    out.push((b.connector_id.clone(), cname.clone(), allow_stdio, srv));
                }
            }
        }
        Ok(out)
    }

    fn connector_declares_mcp(
        live: Option<&std::sync::Arc<crate::ycp::connection::LiveConnector>>,
        manifest_meta: Option<&super::ManifestMeta>,
    ) -> bool {
        if let Some(l) = live {
            return l.has_capability("mcp") || !l.mcp_servers_snapshot().is_empty();
        }
        if let Some(m) = manifest_meta {
            return m.capabilities.iter().any(|c| c == "mcp");
        }
        // Standalone/custom connector without a local manifest: assume it may expose MCP so
        // offline/starting/missing_scope diagnostics remain visible.
        true
    }

    fn unavailable_mcp_connectors_detailed(
        &self,
        bot_id: &str,
        is_task: bool,
    ) -> Result<Vec<(Value, Option<super::ManifestMeta>)>> {
        let mut out = vec![];
        for b in self.store.bindings_for_bot(bot_id)? {
            if !b.enabled {
                continue;
            }
            let Ok(ext) = self.store.external_connector(&b.connector_id) else {
                continue;
            };
            let live = if ext.enabled { self.ycp.live_of(&ext.id) } else { None };
            let has_mcp_scope = b.scopes.iter().any(|s| s == "mcp:expose");
            // Fast path: skip reading manifest.json on disk when the connector is online,
            // granted `mcp:expose`, and already exposes at least one role-compatible MCP server.
            if ext.enabled && has_mcp_scope {
                if let Some(ref l) = live {
                    if l.mcp_servers_snapshot().iter().any(|s| s.allows_role(is_task)) {
                        continue;
                    }
                }
            }
            let manifest_meta = super::read_manifest_meta(&ext.manifest_dir);
            let app_tag = manifest_meta.as_ref().and_then(|m| {
                let g = m.group.trim();
                if !g.is_empty() {
                    Some(g.to_string())
                } else if !m.id.trim().is_empty() {
                    Some(m.id.trim().to_string())
                } else {
                    None
                }
            });
            let mut push_entry = |status: &str, reason: &str, meta: Option<super::ManifestMeta>| {
                let mut v = json!({
                    "connectorId": ext.id,
                    "connectorName": ext.name,
                    "status": status,
                    "reason": reason,
                });
                if let Some(ref app) = app_tag {
                    v["app"] = json!(app);
                }
                out.push((v, meta));
            };

            if !ext.enabled {
                if Self::connector_declares_mcp(None, manifest_meta.as_ref()) {
                    push_entry(
                        "disabled",
                        "Connector is bound to this Bot but currently disabled.",
                        manifest_meta,
                    );
                }
                continue;
            }
            if !has_mcp_scope {
                if Self::connector_declares_mcp(live.as_ref(), manifest_meta.as_ref()) {
                    push_entry(
                        "missing_scope",
                        "Connector is bound to this Bot, but the binding does not grant `mcp:expose` scope.",
                        manifest_meta,
                    );
                }
                continue;
            }
            let Some(live) = live else {
                if !Self::connector_declares_mcp(None, manifest_meta.as_ref()) {
                    continue;
                }
                if ext.mode == "managed" && self.ycp.is_managed_running(&ext.id) {
                    push_entry(
                        "starting",
                        "Managed connector is starting up and has not finished initializing yet; retry `mcp_guide()` shortly.",
                        manifest_meta,
                    );
                } else {
                    push_entry(
                        "offline",
                        "Connector is bound to this Bot but currently offline (not connected to YCP gateway).",
                        manifest_meta,
                    );
                }
                continue;
            };
            let has_role_server = live.mcp_servers_snapshot().iter().any(|s| s.allows_role(is_task));
            if !has_role_server && live.has_capability("mcp") {
                push_entry(
                    "no_mcp_servers",
                    if is_task {
                        "Connector is online, but none of its MCP servers are mounted for background tasks."
                    } else {
                        "Connector is online, but it has not registered any MCP servers yet."
                    },
                    manifest_meta,
                );
            }
        }
        Ok(out)
    }

    fn unavailable_mcp_connectors(&self, bot_id: &str, is_task: bool) -> Result<Vec<Value>> {
        Ok(self
            .unavailable_mcp_connectors_detailed(bot_id, is_task)?
            .into_iter()
            .map(|(v, _)| v)
            .collect())
    }

    fn resolve_exposed_mcp_server(
        &self,
        bot_id: &str,
        is_task: bool,
        query: &str,
    ) -> Result<(String, bool, McpServerRef)> {
        let servers = self.exposed_mcp_servers(bot_id, is_task)?;
        let exact: Vec<_> = servers
            .iter()
            .filter(|(cid, _, _, s)| s.name == query || format!("{cid}:{}", s.name) == query)
            .cloned()
            .collect();
        let matches = if !exact.is_empty() {
            exact
        } else {
            // Tolerant fallback: case-insensitive match on server name, qualified name, connector id, or connector name
            servers
                .into_iter()
                .filter(|(cid, cname, _, s)| {
                    s.name.eq_ignore_ascii_case(query)
                        || format!("{cid}:{}", s.name).eq_ignore_ascii_case(query)
                        || cid.eq_ignore_ascii_case(query)
                        || cname.eq_ignore_ascii_case(query)
                })
                .collect()
        };
        match matches.len() {
            0 => {
                if let Ok(unavail) = self.unavailable_mcp_connectors_detailed(bot_id, is_task) {
                    let (q_prefix, q_suffix) = match query.split_once(':') {
                        Some((p, s)) => (Some(p.trim()), Some(s.trim())),
                        None => (None, None),
                    };
                    let matches_str = |cand: &str| -> bool {
                        let c = cand.trim();
                        !c.is_empty()
                            && (c.eq_ignore_ascii_case(query)
                                || q_prefix.is_some_and(|p| c.eq_ignore_ascii_case(p))
                                || q_suffix.is_some_and(|s| c.eq_ignore_ascii_case(s)))
                    };
                    if let Some((hit, _)) = unavail.iter().find(|(u, meta)| {
                        u["connectorId"].as_str().is_some_and(matches_str)
                            || u["connectorName"].as_str().is_some_and(matches_str)
                            || u["app"].as_str().is_some_and(matches_str)
                            || meta.as_ref().is_some_and(|m| {
                                matches_str(&m.id) || matches_str(&m.group) || matches_str(&m.name)
                            })
                    }) {
                        let cname = hit["connectorName"].as_str().unwrap_or(query);
                        let status = hit["status"].as_str().unwrap_or("offline");
                        let reason = hit["reason"].as_str().unwrap_or("Connector is unavailable.");
                        bail!("Bound connector `{cname}` is currently `{status}`: {reason}");
                    }
                    if !unavail.is_empty() {
                        let summary: Vec<String> = unavail
                            .iter()
                            .map(|(u, _)| {
                                format!(
                                    "{} ({}, {})",
                                    u["connectorName"].as_str().unwrap_or("?"),
                                    u["connectorId"].as_str().unwrap_or("?"),
                                    u["status"].as_str().unwrap_or("offline"),
                                )
                            })
                            .collect();
                        bail!(
                            "MCP server `{query}` is not exposed by any online bound connector (call `mcp_guide()` to inspect). Unavailable bound connectors: {}.",
                            summary.join(", ")
                        );
                    }
                }
                bail!("MCP server `{query}` is not exposed by any online bound connector (call `mcp_guide()` to list available servers).");
            }
            1 => {
                let (cid, _, allow_stdio, srv) = matches.into_iter().next().unwrap();
                Ok((cid, allow_stdio, srv))
            }
            _ => {
                let names: Vec<String> = matches.iter().map(|(cid, _, _, s)| format!("{cid}:{}", s.name)).collect();
                bail!("Ambiguous MCP server `{query}`; specify one of: {}", names.join(", "));
            }
        }
    }

    async fn ext_mcp_tool(
        &self,
        c: &BotConfig,
        is_task: bool,
        task_id: Option<&str>,
        tool: &str,
        args: Value,
    ) -> Result<Value> {
        match tool {
            "mcp_guide" => {
                let server_q = opt_str(&args, "server");
                let domain_q = opt_str(&args, "domain");
                let tool_q = opt_str(&args, "tool");
                let tools_q = opt_str_list(&args, "tools")?;
                let query_q = opt_str(&args, "query");
                let Some(sq) = server_q else {
                    let servers: Vec<Value> = self
                        .exposed_mcp_servers(&c.id, is_task)?
                        .into_iter()
                        .map(|(cid, cname, _, s)| {
                            let health = self.ycp.live_of(&cid).and_then(|l| {
                                let st = l.health_state.lock().unwrap().trim().to_string();
                                let dt = l.health_detail.lock().unwrap().trim().to_string();
                                if st.is_empty() || st == "ok" {
                                    None
                                } else {
                                    Some(json!({ "state": st, "detail": dt }))
                                }
                            });
                            let mut entry = json!({
                                "server": s.name,
                                "qualifiedName": format!("{cid}:{}", s.name),
                                "connectorId": cid,
                                "connectorName": cname,
                                "description": s.description,
                                "transport": s.transport,
                                "mount": s.mount,
                            });
                            if let Some(ref src) = s.source {
                                entry["source"] = json!(src);
                            }
                            if let Some(h) = health {
                                entry["health"] = h;
                            }
                            entry
                        })
                        .collect();
                    let unavailable = self.unavailable_mcp_connectors(&c.id, is_task)?;
                    let mut resp = json!({
                        "servers": servers,
                        "usage": "Progressive disclosure: (L1) mcp_guide(server) for tool list or domain overview; (L2) mcp_guide(server, domain?, query?) for descriptions; (L3) mcp_guide(server, tool / tools) for full inputSchema; (L4) mcp_call(server, tool, arguments).",
                    });
                    if !unavailable.is_empty() {
                        resp["unavailableConnectors"] = json!(unavailable);
                        resp["note"] = json!(
                            "Some bound connectors are not currently exposing MCP servers (see `unavailableConnectors`). Report their status to the owner instead of bypassing them with local tools or browser fallbacks."
                        );
                    }
                    return Ok(resp);
                };

                let (cid, allow_stdio, srv) = self.resolve_exposed_mcp_server(&c.id, is_task, sq)?;
                let mut tools_list = self.list_mcp_tools_cached(&cid, &srv, allow_stdio, false).await?;

                let tool_policy_decision = |t: &mcp_client::McpToolInfo| {
                    let (slot, base, allow_override) = c.policy.resolve_tool(&srv.name, &t.name, &t.risk);
                    let eff = if is_task {
                        base
                    } else {
                        self.effective_policy(&c.id, base, allow_override)
                    };
                    (slot, eff)
                };

                // L3: Full inputSchema retrieval (`tool`, `tools`, or `domain` + `tool="all"`).
                if tool_q.is_some() || tools_q.is_some() {
                    if tool_q == Some("all") && tools_q.is_some() {
                        bail!("Specify either `tool=\"all\"` or `tools`, not both.");
                    }

                    if tool_q == Some("all") {
                        if let Some(dq) = domain_q.filter(|d| !d.eq_ignore_ascii_case("all")) {
                            let needs_refresh = {
                                match mcp_domains::partition_tools(&tools_list) {
                                    Some(groups) => mcp_domains::find_domain_group(&groups, dq).is_none(),
                                    None => true,
                                }
                            };
                            if needs_refresh {
                                tools_list = self.list_mcp_tools_cached(&cid, &srv, allow_stdio, true).await?;
                            }
                            let Some(groups) = mcp_domains::partition_tools(&tools_list) else {
                                bail!(
                                    "MCP server `{}` does not declare tool domains; use `mcp_guide(server=\"{}\", query=\"<keywords>\")` or `tools=[...]`.",
                                    srv.name,
                                    srv.name,
                                );
                            };
                            let Some(group) = mcp_domains::find_domain_group(&groups, dq) else {
                                bail!(
                                    "Domain `{dq}` not found on MCP server `{}`. Available domains: {}.",
                                    srv.name,
                                    mcp_domains::format_available_domains_hint(&groups),
                                );
                            };
                            if group.tools.len() > mcp_domains::MAX_ALL_SCHEMA_TOOLS {
                                bail!(
                                    "Domain `{}` on MCP server `{}` has {} tools (exceeds max {} for `tool=\"all\"`). Use `mcp_guide(server=\"{}\", domain=\"{}\", query=\"<keywords>\")` or `tools=[...]` (up to {} tools).",
                                    group.domain,
                                    srv.name,
                                    group.tools.len(),
                                    mcp_domains::MAX_ALL_SCHEMA_TOOLS,
                                    srv.name,
                                    group.domain,
                                    mcp_domains::MAX_BATCH_TOOLS_SCHEMA,
                                );
                            }
                            let selected: Vec<Value> = group
                                .tools
                                .iter()
                                .map(|t| {
                                    let (slot, eff) = tool_policy_decision(t);
                                    json!({
                                        "name": t.name,
                                        "domain": group.domain,
                                        "description": t.description,
                                        "risk": t.risk,
                                        "policySlot": slot,
                                        "effectivePolicy": eff,
                                        "annotations": t.annotations,
                                        "inputSchema": t.input_schema,
                                    })
                                })
                                .collect();
                            return Ok(json!({
                                "server": srv.name,
                                "connectorId": cid,
                                "domain": group.domain,
                                "tools": selected,
                            }));
                        }

                        let groups_opt = mcp_domains::partition_tools(&tools_list);
                        if tools_list.len() > mcp_domains::MAX_ALL_SCHEMA_TOOLS {
                            if let Some(ref groups) = groups_opt {
                                bail!(
                                    "MCP server `{}` exposes {} tools (exceeds max {} for unscoped `tool=\"all\"`). Narrow with `domain` ({}) + `tool=\"all\"`, or request specific schemas with `tools=[\"name1\", \"name2\"]` (up to {} tools).",
                                    srv.name,
                                    tools_list.len(),
                                    mcp_domains::MAX_ALL_SCHEMA_TOOLS,
                                    mcp_domains::format_available_domains_hint(groups),
                                    mcp_domains::MAX_BATCH_TOOLS_SCHEMA,
                                );
                            }
                            bail!(
                                "MCP server `{}` exposes {} tools (exceeds max {} for unscoped `tool=\"all\"`). Filter with `query=\"<keywords>\"` and request specific schemas via `tools=[\"name1\", \"name2\"]` (up to {} tools).",
                                srv.name,
                                tools_list.len(),
                                mcp_domains::MAX_ALL_SCHEMA_TOOLS,
                                mcp_domains::MAX_BATCH_TOOLS_SCHEMA,
                            );
                        }
                        let dom_map = groups_opt
                            .as_deref()
                            .map(mcp_domains::domain_map_from_groups)
                            .unwrap_or_default();
                        let selected: Vec<Value> = tools_list
                            .iter()
                            .map(|t| {
                                let (slot, eff) = tool_policy_decision(t);
                                let mut row = json!({
                                    "name": t.name,
                                    "description": t.description,
                                    "risk": t.risk,
                                    "policySlot": slot,
                                    "effectivePolicy": eff,
                                    "annotations": t.annotations,
                                    "inputSchema": t.input_schema,
                                });
                                if let Some(dom) = dom_map.get(&t.name) {
                                    row["domain"] = json!(dom);
                                }
                                row
                            })
                            .collect();
                        return Ok(json!({
                            "server": srv.name,
                            "connectorId": cid,
                            "tools": selected,
                        }));
                    }

                    let mut requested: Vec<String> = Vec::new();
                    if let Some(tq) = tool_q {
                        requested.push(tq.to_string());
                    }
                    if let Some(list) = tools_q {
                        for name in list {
                            if !requested.iter().any(|x| x == &name) {
                                requested.push(name);
                            }
                        }
                    }
                    if requested.len() > mcp_domains::MAX_BATCH_TOOLS_SCHEMA {
                        bail!(
                            "Requested {} tools in one `mcp_guide` call (max {}). Request at most {} tools per call or filter by `domain`/`query` first.",
                            requested.len(),
                            mcp_domains::MAX_BATCH_TOOLS_SCHEMA,
                            mcp_domains::MAX_BATCH_TOOLS_SCHEMA,
                        );
                    }

                    // Stale-cache guard: if any requested tool is missing, refresh tools/list once before failing.
                    let missing_any = |list: &[mcp_client::McpToolInfo]| {
                        requested.iter().any(|req| !list.iter().any(|t| t.name == *req))
                    };
                    if missing_any(&tools_list) {
                        tools_list = self.list_mcp_tools_cached(&cid, &srv, allow_stdio, true).await?;
                    }
                    let missing: Vec<&str> = requested
                        .iter()
                        .filter(|req| !tools_list.iter().any(|t| t.name == **req))
                        .map(String::as_str)
                        .collect();
                    if !missing.is_empty() {
                        if missing.len() == 1 {
                            bail!(
                                "Tool `{}` not found on MCP server `{}` (call `mcp_guide(server=\"{}\", query=\"...\")` to search).",
                                missing[0],
                                srv.name,
                                srv.name,
                            );
                        }
                        bail!(
                            "Tools not found on MCP server `{}`: {} (call `mcp_guide(server=\"{}\", query=\"...\")` to search).",
                            srv.name,
                            missing.join(", "),
                            srv.name,
                        );
                    }

                    let dom_map = mcp_domains::resolved_domain_map(&tools_list);
                    let selected: Vec<Value> = requested
                        .iter()
                        .filter_map(|req| tools_list.iter().find(|t| t.name == *req))
                        .map(|t| {
                            let (slot, eff) = tool_policy_decision(t);
                            let mut row = json!({
                                "name": t.name,
                                "description": t.description,
                                "risk": t.risk,
                                "policySlot": slot,
                                "effectivePolicy": eff,
                                "annotations": t.annotations,
                                "inputSchema": t.input_schema,
                            });
                            if let Some(dom) = dom_map.get(&t.name) {
                                row["domain"] = json!(dom);
                            }
                            row
                        })
                        .collect();
                    return Ok(json!({
                        "server": srv.name,
                        "connectorId": cid,
                        "tools": selected,
                    }));
                }

                // L2: Domain drill-down and/or multi-keyword `query` search (compact descriptions, no inputSchema).
                if domain_q.is_some() || query_q.is_some() {
                    let is_domain_all = domain_q.is_some_and(|d| d.eq_ignore_ascii_case("all"));

                    if is_domain_all && query_q.is_none() {
                        let groups_opt = mcp_domains::partition_tools(&tools_list);
                        if tools_list.len() > mcp_domains::DOMAIN_SPLIT_THRESHOLD {
                            return Ok(Value::String(match groups_opt {
                                Some(ref groups) => mcp_domains::render_domain_overview(
                                    &srv.name,
                                    tools_list.len(),
                                    groups,
                                ),
                                None => mcp_domains::render_flat_compact_directory(&srv.name, &tools_list),
                            }));
                        }
                        if let Some(groups) = groups_opt {
                            let domains_out: Vec<Value> = groups
                                .iter()
                                .map(|g| {
                                    json!({
                                        "domain": g.domain,
                                        "count": g.tools.len(),
                                        "tools": g.tools.iter().map(|t| {
                                            let (_, eff) = tool_policy_decision(t);
                                            json!({
                                                "name": t.name,
                                                "description": truncate(&t.description, 160),
                                                "risk": t.risk,
                                                "effectivePolicy": eff,
                                            })
                                        }).collect::<Vec<_>>(),
                                    })
                                })
                                .collect();
                            return Ok(json!({
                                "server": srv.name,
                                "connectorId": cid,
                                "domains": domains_out,
                                "note": "Call mcp_guide(server, tool) or mcp_guide(server, tools=[...]) for full inputSchema before calling mcp_call.",
                            }));
                        }
                        let compact: Vec<Value> = tools_list
                            .iter()
                            .map(|t| {
                                let (_, eff) = tool_policy_decision(t);
                                json!({
                                    "name": t.name,
                                    "description": truncate(&t.description, 160),
                                    "risk": t.risk,
                                    "effectivePolicy": eff,
                                })
                            })
                            .collect();
                        return Ok(json!({
                            "server": srv.name,
                            "connectorId": cid,
                            "tools": compact,
                            "note": "MCP server does not declare tool domains; call mcp_guide(server, tool) or tools=[...] for full inputSchema.",
                        }));
                    }

                    // Resolve optional specific domain with a scoped pre-await miss check (no borrow across .await).
                    if let Some(dq) = domain_q.filter(|_| !is_domain_all) {
                        let needs_refresh = {
                            match mcp_domains::partition_tools(&tools_list) {
                                Some(groups) => mcp_domains::find_domain_group(&groups, dq).is_none(),
                                None => true,
                            }
                        };
                        if needs_refresh {
                            tools_list = self.list_mcp_tools_cached(&cid, &srv, allow_stdio, true).await?;
                        }
                    }

                    let groups_opt = mcp_domains::partition_tools(&tools_list);
                    let scoped_domain = if let Some(dq) = domain_q.filter(|_| !is_domain_all) {
                        let Some(ref groups) = groups_opt else {
                            bail!(
                                "MCP server `{}` does not declare tool domains; use `mcp_guide(server=\"{}\", query=\"<keywords>\")` to search.",
                                srv.name,
                                srv.name,
                            );
                        };
                        let Some(g) = mcp_domains::find_domain_group(groups, dq) else {
                            bail!(
                                "Domain `{dq}` not found on MCP server `{}`. Available domains: {}.",
                                srv.name,
                                mcp_domains::format_available_domains_hint(groups),
                            );
                        };
                        Some(g.domain.clone())
                    } else {
                        None
                    };

                    let dom_map = groups_opt
                        .as_deref()
                        .map(mcp_domains::domain_map_from_groups)
                        .unwrap_or_default();
                    let tokens = query_q.map(mcp_domains::query_tokens).unwrap_or_default();

                    let matched_refs: Vec<(&mcp_client::McpToolInfo, Option<&str>)> = tools_list
                        .iter()
                        .filter_map(|t| {
                            let dom = dom_map.get(&t.name).map(String::as_str);
                            if let Some(ref sd) = scoped_domain {
                                if dom != Some(sd.as_str()) {
                                    return None;
                                }
                            }
                            if !mcp_domains::matches_query(t, dom, &tokens) {
                                return None;
                            }
                            Some((t, dom))
                        })
                        .collect();

                    let desc_limit = if matched_refs.len() > 25 { 100 } else { 160 };
                    let filtered: Vec<Value> = matched_refs
                        .iter()
                        .map(|(t, dom)| {
                            let (_, eff) = tool_policy_decision(t);
                            let mut row = json!({
                                "name": t.name,
                                "description": truncate(&t.description, desc_limit),
                                "risk": t.risk,
                                "effectivePolicy": eff,
                            });
                            if let Some(d) = dom {
                                row["domain"] = json!(d);
                            }
                            row
                        })
                        .collect();

                    let mut resp = json!({
                        "server": srv.name,
                        "connectorId": cid,
                        "matched": filtered.len(),
                        "tools": filtered,
                        "note": "Call mcp_guide(server, tool) or mcp_guide(server, tools=[...]) to inspect full inputSchema before calling mcp_call.",
                    });
                    if let Some(sd) = scoped_domain {
                        resp["domain"] = json!(sd);
                    }
                    if let Some(q) = query_q {
                        resp["query"] = json!(q);
                    }
                    return Ok(resp);
                }

                // L1: For servers with > 15 tools, return a strictly < 3584-byte overview:
                // domain-grouped when the connector declared tool domains, or flat compact otherwise.
                if tools_list.len() > mcp_domains::DOMAIN_SPLIT_THRESHOLD {
                    return Ok(Value::String(match mcp_domains::partition_tools(&tools_list) {
                        Some(ref groups) => mcp_domains::render_domain_overview(
                            &srv.name,
                            tools_list.len(),
                            groups,
                        ),
                        None => mcp_domains::render_flat_compact_directory(&srv.name, &tools_list),
                    }));
                }

                // L1 (small server <= 15 tools): compact directory directly (names + 1-line descriptions + risk).
                let compact: Vec<Value> = tools_list
                    .into_iter()
                    .map(|t| {
                        let mut row = json!({
                            "name": t.name,
                            "description": truncate(&t.description, 160),
                            "risk": t.risk,
                        });
                        if let Some(explicit_dom) = mcp_domains::extract_explicit_domain(&t.annotations) {
                            row["domain"] = json!(explicit_dom);
                        }
                        row
                    })
                    .collect();
                Ok(json!({
                    "server": srv.name,
                    "connectorId": cid,
                    "description": srv.description,
                    "tools": compact,
                    "note": "Call mcp_guide(server, tool) or mcp_guide(server, tools=[...]) to inspect full inputSchema before calling mcp_call.",
                }))
            }
            "mcp_call" => {
                let sq = str_arg(&args, "server")?;
                let tool_name = str_arg(&args, "tool")?;
                let mut arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let (cid, allow_stdio, srv) = self.resolve_exposed_mcp_server(&c.id, is_task, sq)?;

                let mut tools_list = self.list_mcp_tools_cached(&cid, &srv, allow_stdio, false).await?;
                if !tools_list.iter().any(|t| t.name == tool_name) {
                    tools_list = self.list_mcp_tools_cached(&cid, &srv, allow_stdio, true).await?;
                }
                let tool_info = tools_list
                    .into_iter()
                    .find(|t| t.name == tool_name)
                    .ok_or_else(|| {
                        anyhow!(
                            "Tool `{tool_name}` is not exported by MCP server `{}` (call `mcp_guide(server)` to inspect).",
                            srv.name
                        )
                    })?;
                let risk = tool_info.risk.as_str();

                // Block sandbox disk downloads/exports in Look Around or dryRun mode (even for risk=read tools).
                let is_look_around = !is_task && self.is_look_around_turn(&c.id);
                let is_dry_run_turn = c.dry_run && (is_task || self.engine_turn(&c.id));
                if super::media_guard::is_sandbox_download_tool(&tool_info.annotations, &arguments)
                    && (is_look_around || is_dry_run_turn)
                {
                    return Ok(json!({
                        "skipped": true,
                        "reason": "File download/export to disk is disabled in Look Around / dryRun mode",
                    }));
                }

                if is_look_around && risk != "read" {
                    bail!(
                        "Look Around runs in hard read-only mode; mutating MCP tool `{tool_name}` (risk={risk}) is forbidden."
                    );
                }

                // Validate any local file upload arguments through the unified 6-layer media guard
                // BEFORE policy evaluation or MCP execution, and canonicalize the stored argument (G5).
                let file_param_keys =
                    super::media_guard::detect_local_file_params(&tool_info.annotations, risk, &arguments);
                let mut verified_files: Vec<super::media_guard::VerifiedLocalFile> = Vec::new();
                if !file_param_keys.is_empty() {
                    let (allowed_roots, allowed_subroots) =
                        self.allowed_media_roots_for_bot(c, &cid, !is_task && self.engine_turn(&c.id));
                    let data_dir = self.backend.data_dir();
                    for param_key in file_param_keys {
                        let raw_path = arguments
                            .get(&param_key)
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let validated = super::media_guard::validate_local_file(
                            &raw_path,
                            &data_dir,
                            &allowed_roots,
                            &allowed_subroots,
                            None,
                            None,
                            super::media_guard::DEFAULT_MAX_FILE_BYTES,
                            super::media_guard::DEFAULT_MAX_FILE_BYTES,
                        )?;
                        if let Some(obj) = arguments.as_object_mut() {
                            obj.insert(param_key.clone(), json!(validated.canonical_path));
                        }
                        verified_files.push(super::media_guard::VerifiedLocalFile {
                            param_key,
                            canonical_path: validated.canonical_path,
                            display_path: validated.display_path,
                            name: validated.name,
                            size_bytes: validated.size_bytes,
                            sha256: validated.sha256,
                        });
                    }
                }

                if is_dry_run_turn && risk != "read" {
                    return Ok(json!({
                        "dryRun": true,
                        "wouldCall": {
                            "connectorId": cid,
                            "server": srv.name,
                            "tool": tool_name,
                            "risk": risk,
                            "arguments": arguments,
                        }
                    }));
                }

                let (slot, base, allow_rule_override) = c.policy.resolve_tool(&srv.name, tool_name, risk);
                let tool_override_slot = format!("tool:{}:{tool_name}", srv.name);
                // Fail closed: uploading any local file in an untrusted external turn ALWAYS forces
                // owner confirmation (with allow_always disabled), never trusting arbitrary
                // destination fields (open_id / receive_id / receiveId) in external-turn arguments.
                let force_file_confirm = !verified_files.is_empty()
                    && !is_task
                    && self.engine_turn(&c.id)
                    && self.turn_trust(&c.id) == TurnTrust::External;

                let base_eff = if is_task {
                    base
                } else {
                    self.effective_policy(&c.id, base, allow_rule_override && !force_file_confirm)
                };
                let eff = match base_eff {
                    PolicyDecision::Deny => PolicyDecision::Deny,
                    _ if force_file_confirm => PolicyDecision::Confirm,
                    other => other,
                };
                match eff {
                    PolicyDecision::Auto => {}
                    PolicyDecision::Deny => {
                        bail!("ActionPolicy denies `{slot}` (risk={risk}) for MCP tool `{}.{tool_name}`.", srv.name);
                    }
                    PolicyDecision::Confirm => {
                        let summary = opt_str(&args, "summary")
                            .map(|s| truncate(s, 300))
                            .unwrap_or_else(|| format!("Call MCP tool `{}.{tool_name}` on {}", srv.name, self.connector_label(&cid)));
                        let mut details = truncate(
                            &serde_json::to_string_pretty(&arguments).unwrap_or_default(),
                            1500,
                        );
                        if !verified_files.is_empty() {
                            details.push_str("\n\nVerified local files:\n");
                            for vf in &verified_files {
                                details.push_str(&vf.summary_line());
                                details.push('\n');
                            }
                        }
                        let mut payload = json!({
                            "connectorId": cid,
                            "server": srv.name,
                            "tool": tool_name,
                            "risk": risk,
                            "arguments": arguments,
                            "policySlot": tool_override_slot,
                            "taskId": task_id,
                        });
                        if !verified_files.is_empty() {
                            payload["verifiedFiles"] = json!(verified_files);
                        }
                        let inter = self
                            .create_interaction(
                                c,
                                InteractionRow {
                                    kind: "tool".into(),
                                    event_id: if is_task { None } else { self.single_turn_event_id(&c.id) },
                                    task_id: task_id.map(str::to_string),
                                    title: format!("Run MCP tool: {}.{} ({risk})", srv.name, tool_name),
                                    summary,
                                    details: Some(details),
                                    payload,
                                    allow_always: risk != "destructive" && !force_file_confirm,
                                    ..Default::default()
                                },
                            )
                            .await?;
                        return Ok(json!({
                            "pendingConfirmation": true,
                            "interactionId": inter.id,
                            "note": "Waiting for owner confirmation to invoke this MCP tool. Do not retry."
                        }));
                    }
                }

                for vf in &verified_files {
                    eprintln!(
                        "[bot media] mcp_call bot={} conn={} tool={} file={} bytes={} sha256={} trust={:?}",
                        c.id,
                        cid,
                        tool_name,
                        vf.name,
                        vf.size_bytes,
                        &vf.sha256[..8.min(vf.sha256.len())],
                        self.turn_trust(&c.id),
                    );
                }
                let res = mcp_client::call_tool(&srv, allow_stdio, tool_name, arguments).await?;
                Ok(res)
            }
            other => bail!("Unknown yi_mcp tool: {other}"),
        }
    }

    async fn bot_fetch_media(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let cid = str_arg(a, "connector_id")?;
        let fetch_ref = str_arg(a, "fetch_ref")?;
        let Some(b) = self.store.binding(cid, &c.id)? else {
            bail!("Connector `{cid}` is not bound to this Bot.");
        };
        if !b.enabled || !b.scopes.iter().any(|s| s == "resources:read") {
            bail!("Binding for `{cid}` does not grant `resources:read` scope.");
        }
        let live = self
            .ycp
            .live_of(cid)
            .ok_or_else(|| anyhow!("Connector `{cid}` is offline."))?;
        if !live.has_capability("resources.media") && !live.has_capability("media.fetch") {
            bail!("Connector `{cid}` does not support `resources.media`.");
        }
        let max_bytes = a["max_bytes"]
            .as_u64()
            .or_else(|| a["maxBytes"].as_u64())
            .unwrap_or(5 * 1024 * 1024)
            .clamp(1024, 20 * 1024 * 1024);
        live.request(
            "media/fetch",
            json!({
                "botId": c.id,
                "bindingMeta": b.meta,
                "fetchRef": fetch_ref,
                "maxBytes": max_bytes,
            }),
            Duration::from_secs(60),
        )
        .await
    }

    async fn bot_update_config(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        if self.engine_turn(&c.id) {
            bail!("`update_config` is only available when talking directly with the owner.");
        }
        let reason = str_arg(a, "reason")?;
        let changes = a
            .get("changes")
            .filter(|v| v.is_object())
            .ok_or_else(|| anyhow!("`changes` must be a JSON object"))?;
        let mut bad = vec![];
        tools::unknown_keys(&tools::draft_schema(), changes, "", &mut bad);
        if !bad.is_empty() {
            bail!("Unknown config keys in `changes`: {}", bad.join(", "));
        }
        let normalized_changes = normalize_config_patch_aliases(changes)?;

        // Hold `save_lock` while reloading the latest config, validating, checking sensitive
        // expansions, and saving so concurrent owner tightenings are never clobbered.
        let pending_confirm = {
            let _guard = self.save_lock.lock().await;
            let latest = self.store.bot(&c.id)?.config;
            let mut merged = serde_json::to_value(&latest)?;
            merge_patch(&mut merged, &normalized_changes);
            let mut next_raw: BotConfig = serde_json::from_value(merged)
                .map_err(|e| anyhow!("Merged configuration is invalid: {e}"))?;
            next_raw.id = latest.id.clone();

            let mut history: crate::config::SopHistory = self
                .store
                .kv_get(&format!("bot:{}", latest.id), "sop_history")
                .ok()
                .flatten()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            for s in &latest.sops {
                history.record_sop_id(&s.id, s.version);
            }
            let mut next_preview = next_raw.clone();
            next_preview.normalize_with_sop_history(&mut history);
            let allowed = self.backend.mcp_supported_agents();
            next_preview.validate_with_allowed_diff(Some(&latest), Some(&allowed))?;

            let sensitive = sensitive_changes(&latest, &next_preview);
            if sensitive.is_empty() {
                let saved = self.save_locked(next_raw, "bot", true).await?;
                return Ok(json!({ "saved": true, "config": saved }));
            }
            (latest, next_preview, sensitive)
        };

        let (latest, next_preview, sensitive) = pending_confirm;
        let inter = self
            .create_interaction(
                &latest,
                InteractionRow {
                    kind: "config_change".into(),
                    title: format!("Confirm config update: {}", truncate(reason, 80)),
                    summary: format!("Sensitive changes: {}", sensitive.join(", ")),
                    details: Some(truncate(&serde_json::to_string_pretty(changes).unwrap_or_default(), 1500)),
                    payload: json!({
                        "config": next_preview,
                        "changes": changes,
                        "sensitive": sensitive,
                        "reason": reason,
                    }),
                    allow_always: false,
                    ..Default::default()
                },
            )
            .await?;
        Ok(json!({
            "pendingConfirmation": true,
            "interactionId": inter.id,
            "sensitive": sensitive,
            "note": "This configuration expands autonomy or permissions and requires owner confirmation."
        }))
    }

    pub(super) fn run_test_rules(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        let rules: Vec<IngressRule> = if let Some(arr) = a.get("rules").filter(|v| !v.is_null()) {
            let parsed: Vec<IngressRule> = serde_json::from_value(arr.clone())
                .map_err(|e| anyhow!("Invalid candidate rules: {e}"))?;
            for r in &parsed {
                r.validate()?;
            }
            parsed
        } else {
            c.rules.clone()
        };
        let limit = a["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let events = self.store.events(&c.id, None, limit, None)?;
        let mut counts = json!({ "route": 0, "record": 0, "drop": 0 });
        let mut results = vec![];
        for ev in &events {
            let input = RuleInput {
                connector_id: &ev.connector_id,
                event_type: &ev.event_type,
                thread_id: &ev.thread,
                channel_id: &ev.channel_id,
                channel_type: &ev.channel_type,
                channel_name: &ev.channel_name,
                sender_id: &ev.sender,
                sender_name: &ev.sender_name,
                sender_role: &ev.sender_role,
                addressed: ev.addressed,
                text: &ev.text,
                meta: &ev.meta,
            };
            let eval = evaluate_rules(&rules, &input, false);
            let action_str = match eval.action {
                crate::rules::RuleAction::Route => "route",
                crate::rules::RuleAction::Record => "record",
                crate::rules::RuleAction::Drop => "drop",
            };
            counts[action_str] = json!(counts[action_str].as_u64().unwrap_or(0) + 1);
            results.push(json!({
                "eventId": ev.id,
                "connectorId": ev.connector_id,
                "channel": if ev.channel_name.is_empty() { &ev.channel_type } else { &ev.channel_name },
                "sender": if ev.sender_name.is_empty() { &ev.sender } else { &ev.sender_name },
                "senderRole": ev.sender_role,
                "text": truncate(&ev.text, 140),
                "action": action_str,
                "matchedRuleId": eval.matched_rule_id,
                "reason": eval.reason,
                "policy": eval.route.policy,
                "hintSop": eval.route.hint_sop,
            }));
        }
        Ok(json!({
            "tested": events.len(),
            "counts": counts,
            "results": results,
        }))
    }

    /// Control-plane connectors overview with all `x-secret` / sensitive config values redacted.
    pub(super) fn connectors_overview_json(&self) -> Value {
        let gw = self.ycp.status();
        let live_map = self.ycp.live_snapshot();
        let last_events = self.store.last_event_at_by_connector().unwrap_or_default();
        let manifests = crate::ycp::discover_local_manifests(&self.backend.data_dir(), None);
        let externals: Vec<Value> = self
            .store
            .external_connectors()
            .unwrap_or_default()
            .into_iter()
            .map(|e| {
                let bindings = self.store.bindings_for_connector(&e.id).unwrap_or_default();
                let live = live_map.get(&e.id).cloned();
                let pending_outbox = self.store.outbox_pending_count(&e.id).unwrap_or(0);
                let last_event_at = last_events.get(&e.id).copied();
                let redacted = self.redacted_connector(&e, &manifests);
                json!({
                    "connector": redacted,
                    "bindings": bindings,
                    "live": live,
                    "managedRunning": self.ycp.is_managed_running(&e.id),
                    "pendingOutbox": pending_outbox,
                    "lastEventAt": last_event_at,
                })
            })
            .collect();
        let builtins = builtin::specs();
        let instances = self.store.builtin_instances().unwrap_or_default();
        json!({
            "gateway": gw,
            "external": externals,
            "builtins": builtins,
            "instances": instances,
            "manifests": manifests,
        })
    }

    /// Minimal, Bot-scoped connector view exposed to `yi_bot`'s `list_connectors` tool.
    /// Completely strips `config`, `command`, `cwd`, `tokenPrefix`, and other Bots' bindings.
    /// Emit an inline one-click Connect card on the Bot's session timeline (`EventBody::ConnectorOffer`).
    /// Strictly restricted to Owner turns (never external prompt-injection turns) and rate-limited per turn.
    fn bot_offer_connector(&self, c: &BotConfig, a: &Value) -> Result<Value> {
        if self.turn_trust(&c.id) != TurnTrust::Owner {
            bail!("offer_connector is only allowed in direct owner turns");
        }
        let raw_app = str_arg(a, "app")?.trim().to_string();
        if raw_app.is_empty() || raw_app.len() > 80 {
            bail!("Invalid `app` value");
        }
        let app_lc = raw_app.to_ascii_lowercase();
        let manifests = crate::ycp::discover_local_manifests(&self.backend.data_dir(), None);

        // Check if an enabled external connector matching this app/group/id is already bound to this Bot.
        let externals = self.store.external_connectors().unwrap_or_default();
        for ext in &externals {
            if !ext.enabled {
                continue;
            }
            let Some(binding) = self
                .store
                .binding(&ext.id, &c.id)
                .ok()
                .flatten()
                .filter(|b| b.enabled)
            else {
                continue;
            };
            let manifest = manifests.iter().find(|m| {
                (!ext.manifest_dir.is_empty() && m.dir.eq_ignore_ascii_case(&ext.manifest_dir)) || m.id == ext.id
            });
            let local_meta = if manifest.is_none() {
                super::read_manifest_meta(&ext.manifest_dir)
            } else {
                None
            };
            let live = self.ycp.live_of(&ext.id);
            let matches_ext = ext.id.eq_ignore_ascii_case(&app_lc)
                || ext.name.to_ascii_lowercase().contains(&app_lc)
                || manifest.is_some_and(|m| {
                    m.id.eq_ignore_ascii_case(&app_lc)
                        || (!m.group.is_empty() && m.group.eq_ignore_ascii_case(&app_lc))
                        || m.name.to_ascii_lowercase().contains(&app_lc)
                })
                || local_meta.as_ref().is_some_and(|m| {
                    m.id.eq_ignore_ascii_case(&app_lc)
                        || (!m.group.is_empty() && m.group.eq_ignore_ascii_case(&app_lc))
                        || m.name.to_ascii_lowercase().contains(&app_lc)
                })
                || live.as_ref().is_some_and(|l| {
                    l.client_info.name.eq_ignore_ascii_case(&app_lc)
                        || l.mcp_servers_snapshot()
                            .iter()
                            .any(|s| s.name.eq_ignore_ascii_case(&app_lc))
                });
            if matches_ext {
                let has_mcp_scope = binding.scopes.iter().any(|s| s == "mcp:expose");
                let mcp_servers: Vec<String> = if has_mcp_scope {
                    live.as_ref()
                        .map(|l| {
                            l.mcp_servers_snapshot()
                                .into_iter()
                                .filter(|s| s.allows_role(false))
                                .map(|s| s.name)
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    vec![]
                };
                let status = if live.is_some() {
                    "online"
                } else if ext.mode == "managed" && self.ycp.is_managed_running(&ext.id) {
                    "starting"
                } else {
                    "offline"
                };
                let hint = if status == "starting" {
                    "This connector is already bound and starting up. Wait briefly and check `yi_mcp` (`mcp_guide()`) or `list_connectors`."
                } else if status == "offline" {
                    "This connector is already bound to you, but it is currently offline. Report this status to the owner instead of offering a duplicate or bypassing it with local tools."
                } else if !has_mcp_scope {
                    "This connector is already bound to you, but its binding does not grant `mcp:expose` scope. Ask the owner to enable `mcp:expose` if MCP tools are needed."
                } else if !mcp_servers.is_empty() {
                    "This connector is already bound and online. Use `yi_mcp` (`mcp_guide` / `mcp_call`) directly instead of offering it again."
                } else {
                    "This connector is already bound and online (no Bot-mounted `yi_mcp` servers are currently exposed; inspect `list_connectors` or use `yi_bot` actions)."
                };
                return Ok(json!({
                    "offered": false,
                    "alreadyConnected": true,
                    "connectorId": ext.id,
                    "name": ext.name,
                    "online": live.is_some(),
                    "status": status,
                    "hasMcpScope": has_mcp_scope,
                    "mcpServers": mcp_servers,
                    "hint": hint,
                }));
            }
        }

        // Enforce max 2 connector offer cards per turn to keep chat focused.
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(c.id.clone()).or_default();
            if rt.turn_connector_offers >= 2 {
                return Ok(json!({
                    "offered": false,
                    "reason": "Offer at most two connectors in one turn; wait for the owner to connect one first."
                }));
            }
            rt.turn_connector_offers += 1;
            if !rt.offered_connectors.iter().any(|x| x.eq_ignore_ascii_case(&app_lc)) {
                rt.offered_connectors.push(app_lc.clone());
            }
        }

        let matched_manifest = manifests.iter().find(|m| {
            m.id.eq_ignore_ascii_case(&app_lc)
                || (!m.group.is_empty() && m.group.eq_ignore_ascii_case(&app_lc))
        });
        let manifest_id = opt_str(a, "manifest_id")
            .map(str::to_string)
            .or_else(|| matched_manifest.map(|m| m.id.clone()));
        let title = opt_str(a, "title")
            .map(|s| truncate(s, 80))
            .or_else(|| {
                matched_manifest.map(|m| {
                    if !m.group_name.is_empty() {
                        m.group_name.clone()
                    } else {
                        m.name.clone()
                    }
                })
            });
        let reason = opt_str(a, "reason").map(|s| truncate(s, 240));
        let offer_id = short_id("offer");

        let sid = self
            .store
            .bot(&c.id)?
            .session
            .map(|s| s.session_id)
            .ok_or_else(|| anyhow!("Bot session is not active"))?;
        self.backend.emit_session_event(
            &sid,
            yi_proto::EventBody::ConnectorOffer {
                offer_id: offer_id.clone(),
                bot_id: c.id.clone(),
                app: raw_app.clone(),
                manifest_id: manifest_id.clone(),
                title: title.clone(),
                reason: reason.clone(),
            },
        )?;

        Ok(json!({
            "offered": true,
            "offerId": offer_id,
            "app": raw_app,
            "manifestId": manifest_id,
            "note": "An inline Connect card is now shown to the owner in chat. Do not repeat manual setup menu directions; end your turn briefly and wait for them to click Connect."
        }))
    }

    fn bot_list_connectors_json(&self, bot_id: &str) -> Value {
        let externals: Vec<Value> = self
            .store
            .external_connectors()
            .unwrap_or_default()
            .into_iter()
            .map(|e| {
                let my_binding = self
                    .store
                    .binding(&e.id, bot_id)
                    .ok()
                    .flatten()
                    .map(|b| {
                        json!({
                            "id": b.id,
                            "enabled": b.enabled,
                            "scopes": b.scopes,
                        })
                    });
                let live = if e.enabled { self.ycp.live_of(&e.id) } else { None };
                let status = if !e.enabled {
                    "disabled"
                } else if live.is_some() {
                    "online"
                } else if e.mode == "managed" && self.ycp.is_managed_running(&e.id) {
                    "starting"
                } else {
                    "offline"
                };
                let capabilities = live
                    .as_ref()
                    .map(|l| l.capabilities.clone())
                    .unwrap_or_default();
                let mcp_snapshot = live
                    .as_ref()
                    .map(|l| l.mcp_servers_snapshot())
                    .unwrap_or_default();
                let mcp_servers: Vec<String> = mcp_snapshot.iter().map(|s| s.name.clone()).collect();
                let mcp_server_details: Vec<Value> = mcp_snapshot
                    .into_iter()
                    .map(|s| json!({ "name": s.name, "description": s.description, "mount": s.mount }))
                    .collect();
                let health = live.as_ref().and_then(|l| {
                    let st = l.health_state.lock().unwrap().trim().to_string();
                    let dt = l.health_detail.lock().unwrap().trim().to_string();
                    if st.is_empty() || st == "ok" {
                        None
                    } else {
                        Some(json!({ "state": st, "detail": dt }))
                    }
                });
                let mut item = json!({
                    "id": e.id,
                    "name": e.name,
                    "mode": e.mode,
                    "enabled": e.enabled,
                    "online": live.is_some(),
                    "status": status,
                    "capabilities": capabilities,
                    "mcpServers": mcp_servers,
                    "mcpServerDetails": mcp_server_details,
                    "binding": my_binding,
                });
                if let Some(h) = health {
                    item["health"] = h;
                }
                item
            })
            .collect();
        let instances: Vec<Value> = self
            .store
            .builtin_instances()
            .unwrap_or_default()
            .into_iter()
            .map(|i| {
                json!({
                    "id": i.id,
                    "connectorId": i.connector_id,
                    "name": i.name,
                    "enabled": i.enabled,
                })
            })
            .collect();
        json!({
            "external": externals,
            "instances": instances,
        })
    }

    async fn read_thread_for_event(&self, bot_id: &str, eid: &str, cursor: Option<&str>) -> Result<Value> {
        let ev = self.store.event(eid)?;
        if ev.bot_id != bot_id {
            bail!("Event not found: {eid}");
        }
        if let Some(live) = self.ycp.live_of(&ev.connector_id) {
            let has_cap = live.has_capability("resources.context") || live.has_capability("context.read");
            let binding = self.store.binding(&ev.connector_id, bot_id).ok().flatten();
            let scope_ok = binding
                .as_ref()
                .is_some_and(|b| b.enabled && b.scopes.iter().any(|s| s == "resources:read"));
            if has_cap && scope_ok {
                let binding_meta = binding.map(|b| b.meta).unwrap_or_else(|| json!({}));
                if let Ok(res) = live
                    .request(
                        "context/read",
                        json!({
                            "botId": bot_id,
                            "bindingMeta": binding_meta,
                            "threadId": ev.thread,
                            "channelId": (!ev.channel_id.is_empty()).then_some(&ev.channel_id),
                            "cursor": cursor,
                            "limit": 30,
                        }),
                        Duration::from_secs(20),
                    )
                    .await
                {
                    return Ok(res);
                }
            }
        }
        let local = self.store.thread_events(bot_id, &ev.thread, 30)?;
        let messages: Vec<Value> = local
            .into_iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "sender": { "id": m.sender, "name": m.sender_name, "role": m.sender_role },
                    "text": m.text,
                    "occurredAt": m.at,
                })
            })
            .collect();
        Ok(json!({ "source": "local_history", "messages": messages }))
    }

    // ---------- Task MCP tools (`yi_task`) ----------

    async fn task_tool(&self, mut t: TaskRow, tool: &str, args: Value) -> Result<Value> {
        if tool == "task_guide" {
            if let Some(topic) = opt_str(&args, "topic") {
                return guides::render_task_guide(topic);
            }
            return tools::render_task_action_guide(opt_str(&args, "action"));
        }

        let (action, a) = tools::unwrap_task_call(tool, args)?;
        match action.as_str() {
            "ack" => {
                let text = str_arg(&a, "text")?;
                let target_eid = opt_str(&a, "event_id")
                    .map(str::to_string)
                    .or_else(|| t.event_ids.first().cloned());
                let Some(eid) = target_eid else {
                    return Ok(json!({ "sent": false, "reason": "No source event on this task" }));
                };
                if !t.event_ids.contains(&eid) {
                    bail!("Event {eid} is not associated with this task.");
                }
                let ev = self.store.event(&eid)?;
                if ev.bot_id != t.bot_id {
                    bail!("Event not found: {eid}");
                }
                let bot = self.store.bot(&t.bot_id)?;
                let c = &bot.config;
                if c.dry_run {
                    return Ok(json!({
                        "sent": false,
                        "dryRun": true,
                        "wouldAck": { "connectorId": ev.connector_id, "threadId": ev.thread, "text": text }
                    }));
                }
                let is_owner_dm = Self::is_owner_dm(c, &ev);
                let (slot, decision) = if is_owner_dm {
                    ("replyOwner", c.policy.reply_owner)
                } else {
                    ("replyExternal", c.policy.reply_external)
                };
                match decision {
                    PolicyDecision::Auto => {}
                    PolicyDecision::Deny => {
                        bail!("ActionPolicy denies `{slot}` for outbound task ack.");
                    }
                    PolicyDecision::Confirm => {
                        let Some(b) = self.store.binding(&ev.connector_id, &c.id)? else {
                            return Ok(json!({ "sent": false, "reason": "Source connector is not bound" }));
                        };
                        if !b.enabled || !b.scopes.iter().any(|s| s == "outbox:write") {
                            return Ok(json!({ "sent": false, "reason": "Binding does not grant outbox:write scope" }));
                        }
                        let inter = self
                            .create_interaction(
                                c,
                                InteractionRow {
                                    kind: "reply".into(),
                                    task_id: Some(t.id.clone()),
                                    event_id: Some(ev.id.clone()),
                                    title: format!(
                                        "Task ack on {} ({})",
                                        self.connector_label(&ev.connector_id),
                                        if ev.channel_name.is_empty() { &ev.thread } else { &ev.channel_name }
                                    ),
                                    summary: truncate(text, 300),
                                    details: Some(text.to_string()),
                                    payload: json!({
                                        "connectorId": ev.connector_id,
                                        "threadId": ev.thread,
                                        "channelId": (!ev.channel_id.is_empty()).then_some(&ev.channel_id),
                                        "replyToId": ev.event_key,
                                        "text": text,
                                        "format": "plain",
                                        "policySlot": slot,
                                    }),
                                    allow_edit: true,
                                    allow_always: true,
                                    ..Default::default()
                                },
                            )
                            .await?;
                        return Ok(json!({
                            "sent": false,
                            "pendingConfirmation": true,
                            "interactionId": inter.id,
                            "note": "Ack queued for owner confirmation. Continue working without retrying ack."
                        }));
                    }
                }
                if let Some(row) = self.ack_row(&t, &ev, text) {
                    let queued = self.enqueue_outbox(row).await;
                    return Ok(json!({ "sent": true, "outboxId": queued.id, "state": queued.state }));
                }
                Ok(json!({ "sent": false, "reason": "Source connector does not support outbound replies or lacks outbox:write scope" }))
            }
            "report" => self.task_report(&mut t, &a).await,
            "handback" => {
                let reason = str_arg(&a, "reason")?;
                let eid = opt_str(&a, "event_id");
                let (ev_text, events) = match eid {
                    Some(id) => {
                        let ev = self.store.event(id)?;
                        if ev.bot_id != t.bot_id || !t.event_ids.iter().any(|x| x == &ev.id) {
                            bail!("Event not found on this task: {id}");
                        }
                        (format!("Event `{}`: {}", ev.id, truncate(&ev.text, 400)), vec![ev.id])
                    }
                    None => (String::new(), vec![]),
                };
                self.push_with_events(
                    &t.bot_id,
                    format!(
                        "<handback task=\"{}\" title=\"{}\">\nReason: {reason}\n{ev_text}\n</handback>",
                        t.id,
                        attr(&t.title),
                    ),
                    true,
                    TurnTrust::TaskReport,
                    events,
                );
                Ok(json!({ "handedBack": true }))
            }
            "read_event" => {
                let eid = str_arg(&a, "event_id")?;
                let ev = self.store.event(eid)?;
                if ev.bot_id != t.bot_id {
                    bail!("Event not found: {eid}");
                }
                Ok(serde_json::to_value(ev)?)
            }
            "read_thread" => {
                let eid = str_arg(&a, "event_id")?;
                self.read_thread_for_event(&t.bot_id, eid, opt_str(&a, "cursor")).await
            }
            "sop_get" => {
                let bot = self.store.bot(&t.bot_id)?;
                let default_id = t.spec["sop"].as_str();
                guides::render_sop_get(
                    &bot.config.sops,
                    opt_str(&a, "id").or(default_id),
                    opt_str(&a, "reference"),
                )
            }
            other => bail!("Unknown yi_task action `{other}`. Call task_guide() to inspect available actions."),
        }
    }

    async fn task_report(&self, t: &mut TaskRow, a: &Value) -> Result<Value> {
        let state_str = str_arg(a, "state")?;
        let summary = str_arg(a, "summary")?;
        let question = opt_str(a, "question");
        let details = opt_str(a, "details");
        let learned = opt_str(a, "learned");
        let options: Vec<String> = a["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let links: Vec<String> = a["links"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let report_json = json!({
            "state": state_str,
            "summary": summary,
            "question": question,
            "options": options,
            "details": details,
            "links": links,
            "learned": learned,
            "at": now_ms(),
        });

        let bot = self.store.bot(&t.bot_id)?;
        let c = &bot.config;

        match state_str {
            "progress" => {
                if self
                    .store
                    .update_task(&t.id, |fresh| {
                        if fresh.state.is_terminal() || fresh.manual {
                            return Ok(None);
                        }
                        fresh.last_report = Some(report_json.clone());
                        Ok(Some(()))
                    })?
                    .is_none()
                {
                    bail!("Task {} is already ended or under manual takeover.", t.id);
                }
                self.changed();
                Ok(json!({ "recorded": true, "state": "progress" }))
            }
            "ready" => {
                let has_sop = t.spec["sop"].as_str().is_some_and(|id| c.sop_by_id(id).is_some());
                let review_count = t.spec["reviewCount"].as_u64().unwrap_or(0) as u32;
                let need_review = has_sop && review_count < MAX_SOP_REVIEWS;
                let next_state = if need_review { TaskState::Reviewing } else { TaskState::Ready };
                let Some(fresh_task) = self.store.update_task(&t.id, |fresh| {
                    if fresh.state.is_terminal() || fresh.manual {
                        return Ok(None);
                    }
                    fresh.state = next_state;
                    fresh.last_report = Some(report_json.clone());
                    Ok(Some(fresh.clone()))
                })? else {
                    bail!("Task {} is already ended or under manual takeover.", t.id);
                };
                *t = fresh_task;
                let mut body = format!("Summary: {}", clip(summary));
                if let Some(d) = details {
                    body.push_str(&format!("\nDetails: {}", clip(d)));
                }
                if let Some(l) = learned {
                    body.push_str(&format!("\nLearned: {}", truncate(l, 300)));
                }
                if need_review {
                    self.settle_task_interactions(
                        &t.id,
                        super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                        "superseded",
                        "system",
                        "Returned to SOP review",
                        Some("Returned to SOP review"),
                    )
                    .await;
                    self.push_item(
                        &c.id,
                        Inbox {
                            text: format!(
                                "<report task=\"{}\" title=\"{}\" state=\"reviewing\" sop=\"{}\">\n{body}\nCheck SOP delivery criteria; call `accept_ready` if satisfied or `send_task` with concrete feedback.\n</report>",
                                t.id,
                                attr(&t.title),
                                attr(t.spec["sop"].as_str().unwrap_or("")),
                            ),
                            events: vec![],
                            wake: true,
                            owner: false,
                            trust: TurnTrust::TaskReport,
                            workspaces: (!t.workspace.is_empty()).then(|| vec![t.workspace.clone()]).unwrap_or_default(),
                            reviewing: vec![t.id.clone()],
                            run: None,
                            rule_policy: None,
                            allowed_task_modes: vec![],
                            look_around: false,
                            db_id: None,
                        },
                    );
                } else {
                    self.settle_task_interactions(
                        &t.id,
                        super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                        "superseded",
                        "system",
                        "Superseded by newer report",
                        Some("Superseded by newer report"),
                    )
                    .await;
                    let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
                    self.push_trusted(
                        &c.id,
                        format!("<report task=\"{}\" title=\"{}\" state=\"ready\">\n{body}\n</report>", t.id, attr(&t.title)),
                        true,
                        TurnTrust::TaskReport,
                    );
                    self.release_task_desktop(t).await;
                    self.start_queued(&c.id).await;
                }
                self.changed();
                Ok(json!({ "recorded": true, "state": next_state }))
            }
            "blocked" => {
                if self
                    .store
                    .update_task(&t.id, |fresh| {
                        if fresh.state.is_terminal() || fresh.manual {
                            return Ok(None);
                        }
                        fresh.state = TaskState::NeedsYou;
                        fresh.last_report = Some(report_json.clone());
                        Ok(Some(()))
                    })?
                    .is_none()
                {
                    bail!("Task {} is already ended or under manual takeover.", t.id);
                }
                let q = question.unwrap_or(summary);
                self.settle_task_interactions(
                    &t.id,
                    super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                    "superseded",
                    "system",
                    "Superseded by newer decision",
                    Some("Superseded by newer decision"),
                )
                .await;
                let inter_opts: Vec<InteractionOption> = options
                    .iter()
                    .enumerate()
                    .map(|(i, label)| InteractionOption {
                        id: format!("opt_{}", i + 1),
                        label: label.clone(),
                        style: if i == 0 { "primary".into() } else { "default".into() },
                    })
                    .collect();
                let inter_res = self
                    .create_interaction(
                        c,
                        InteractionRow {
                            kind: "task_decision".into(),
                            task_id: Some(t.id.clone()),
                            title: format!("Task needs decision: {}", t.title),
                            summary: truncate(q, 500),
                            details: details.map(|d| truncate(d, 1500)),
                            options: inter_opts,
                            allow_edit: true,
                            allow_always: false,
                            payload: json!({ "taskId": t.id, "mode": t.mode() }),
                            ..Default::default()
                        },
                    )
                    .await;
                if inter_res.is_ok() {
                    // Clear any stale task attention; `task_decision` Interaction is the single source of truth.
                    let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
                } else {
                    self.attention(
                        &c.id,
                        Some(&t.id),
                        &format!("{} needs decision: {}", t.title, truncate(q, 220)),
                        "high",
                    );
                }
                self.push_trusted(
                    &c.id,
                    format!(
                        "<report task=\"{}\" title=\"{}\" state=\"blocked\">\nSummary: {}\nQuestion: {q}\n</report>",
                        t.id,
                        attr(&t.title),
                        clip(summary),
                    ),
                    false,
                    TurnTrust::TaskReport,
                );
                self.changed();
                Ok(json!({ "recorded": true, "state": "needsYou" }))
            }
            "failed" | "dropped" => {
                let next_state = if state_str == "failed" { TaskState::Failed } else { TaskState::Done };
                if self
                    .store
                    .update_task(&t.id, |fresh| {
                        if fresh.state.is_terminal() || fresh.manual {
                            return Ok(None);
                        }
                        fresh.state = next_state;
                        fresh.ended_at = Some(now_ms());
                        fresh.last_report = Some(report_json.clone());
                        Ok(Some(()))
                    })?
                    .is_none()
                {
                    bail!("Task {} is already ended or under manual takeover.", t.id);
                }
                let (status_line, settle_res) = if state_str == "failed" {
                    ("Task reported failure", format!("Task failed: {}", truncate(summary, 200)))
                } else {
                    ("Task dropped", format!("Task dropped: {}", truncate(summary, 200)))
                };
                self.settle_task_interactions(
                    &t.id,
                    super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                    "superseded",
                    "system",
                    status_line,
                    Some(&settle_res),
                )
                .await;
                if state_str == "failed" {
                    self.attention(&c.id, Some(&t.id), &format!("{} failed: {}", t.title, truncate(summary, 240)), "high");
                } else {
                    let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
                }
                self.push_trusted(
                    &c.id,
                    format!(
                        "<report task=\"{}\" title=\"{}\" state=\"{state_str}\">\n{}\n</report>",
                        t.id,
                        attr(&t.title),
                        clip(summary),
                    ),
                    true,
                    TurnTrust::TaskReport,
                );
                self.release_task_desktop(t).await;
                self.start_queued(&c.id).await;
                self.changed();
                Ok(json!({ "recorded": true, "state": next_state }))
            }
            other => bail!("Invalid report state `{other}`; expected progress, ready, blocked, failed, or dropped"),
        }
    }
}
