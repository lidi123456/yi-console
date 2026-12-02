use super::helpers::{attr, blocking, default_name, local_day, now_ms, resolve_memory_scope, secrets_note, short_id, stats, truncate};
use super::{Engine, Inbox, TurnTrust, APP_KV};
use crate::config::BotConfig;
use crate::connectors::builtin::{self, APP_INSTANCE};
use crate::connectors::{self, package};
use crate::prompt;
use crate::store::{ApprovalState, EventDisposition, Instance, TaskState};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use yi_proto::{error_codes, AppError};

impl Engine {
    // ---------- frontend commands ----------

    pub async fn command(&self, cmd: &str, a: Value) -> Result<Value> {
        let s = |k: &str| -> Result<String> {
            a[k].as_str().map(str::to_string).ok_or_else(|| {
                anyhow::Error::from(
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        format!("Missing parameter: {k}"),
                    )
                    .param("param", k),
                )
            })
        };
        let r = match cmd {
            "bots.list" => self.list()?,
            // The hosts of this app, for editing Bots from a phone or yi-web (their own host ids differ)
            "bots.hosts" => self.hub()?.call("hosts.list", json!({})).await?,
            "bots.get" => {
                let b = self.store.bot(&s("id")?)?;
                json!({
                    "bot": b,
                    "prompts": self.store.prompts(&b.config.id)?,
                    "memories": self.store.memories(&b.config.id, None)?,
                    "preview": self.bot_prompt(&b.config),
                })
            }
            "bots.defaults" => json!({
                "shared": prompt::SHARED, "bot": prompt::BOT, "task": prompt::TASK, "dispatch": prompt::DISPATCH,
                "work": prompt::WORK, "communication": prompt::COMMUNICATION_DEFAULTS,
                "configStub": prompt::CONFIG_STUB, "pluginStub": prompt::PLUGIN_STUB,
            }),
            "bots.preview" => {
                let mut c: BotConfig = serde_json::from_value(a["bot"].clone())?;
                c.normalize();
                let bot_stub = self.bot_prompt(&c);
                let task_stub = prompt::task_prompt(&c);
                let sops_l0 = prompt::format_sops_for_bot(&c.sops);
                let manifests = self.manifests();
                let instances = self.store.instances().unwrap_or_default();
                let guides = crate::guides::bot_guide_topics(&c, &manifests, &instances);
                let task_guides = crate::guides::task_guide_topics();
                let bot_stub_chars = bot_stub.chars().count();
                let on_demand_chars: usize = guides.iter().map(|g| g.chars).sum::<usize>()
                    + task_guides.iter().map(|g| g.chars).sum::<usize>();
                let saved_percent = if bot_stub_chars + on_demand_chars > 0 {
                    ((on_demand_chars as f64 / (bot_stub_chars + on_demand_chars) as f64) * 100.0).round() as u32
                } else {
                    0
                };
                json!({
                    "bot": bot_stub,
                    "task": task_stub,
                    "sopsL0": sops_l0,
                    "guides": guides,
                    "taskGuides": task_guides,
                    "stats": {
                        "botStubChars": bot_stub_chars,
                        "onDemandChars": on_demand_chars,
                        "savedPercent": saved_percent,
                    }
                })
            }
            "bots.save" => {
                let c: BotConfig = serde_json::from_value(a["bot"].clone()).map_err(|e| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.invalidConfig",
                        format!("Invalid Bot configuration: {e}"),
                    )
                    .param("cause", e.to_string())
                })?;
                let origin = a["origin"].as_str().unwrap_or("form").to_string();
                serde_json::to_value(self.save(c, &origin).await?)?
            }
            "bots.setEnabled" => {
                let id = s("id")?;
                let enabled = a["enabled"].as_bool().unwrap_or(true);
                serde_json::to_value(
                    self.save_mut_with(&id, "form", true, move |c| {
                        c.enabled = enabled;
                        Ok(())
                    })
                    .await?,
                )?
            }
            "bots.delete" => {
                let id = s("id")?;
                let sessions = a["sessions"].as_bool().unwrap_or(true);
                let kept = self.delete_bot(&id, sessions).await?;
                json!({"worktreesKept": kept})
            }
            "bots.restart" => {
                let id = s("id")?;
                serde_json::to_value(self.ensure_session(&id).await?)?
            }
            "bots.promptRestore" => {
                let id = s("id")?;
                let rev = a["revision"].as_u64().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: revision",
                    )
                    .param("param", "revision")
                })? as u32;
                let r = self.store.prompts(&id)?.into_iter().find(|p| p.revision == rev).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "bots.promptRevisionNotFound",
                        format!("Prompt revision {rev} not found"),
                    )
                    .param("revision", rev)
                })?;
                serde_json::to_value(
                    self.save_mut_with(&id, "restore", true, move |c| {
                        c.prompt = r.sections;
                        c.sops = r.sops;
                        // Clear dangling routine -> SOP links when restoring an older revision without that SOP
                        for rt in &mut c.routines {
                            if let Some(sid) = rt.sop_id.as_deref() {
                                if !c.sops.iter().any(|s| s.id == sid) {
                                    rt.sop_id = None;
                                }
                            }
                        }
                        Ok(())
                    })
                    .await?,
                )?
            }
            "bots.create" => {
                // A new Bot from the new-session page: where and with what it runs, and its role in the owner's words.
                // Everything else starts at the defaults; the Bot offers the setup in its first reply
                let host = s("host")?;
                let tool = s("tool")?;
                let role = a["role"].as_str().map(str::trim).filter(|r| !r.is_empty()).ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.roleRequired",
                        "Describe what this Bot is responsible for first",
                    )
                })?.to_string();
                let cwd = a["cwd"].as_str().map(str::trim).filter(|c| !c.is_empty()).ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.cwdRequired",
                        "Select a working directory",
                    )
                })?.to_string();
                let opt = |k: &str| a[k].as_str().filter(|v| !v.is_empty()).map(str::to_string);
                let c: BotConfig = serde_json::from_value(json!({
                    "name": default_name(&role),
                    "enabled": true,
                    "workspaces": [{"host": host, "cwd": cwd}],
                    "bot": {"host": host, "tool": tool, "model": opt("model"), "effort": opt("effort"), "permissionMode": opt("permissionMode")},
                    "task": {"tool": tool, "model": opt("model"), "effort": opt("effort")},
                    "accept": "observe",
                    "approval": {"reply": true, "write": true},
                    "prompt": {"role": role},
                }))?;
                let saved = self.save_with(c, "create", false).await?;
                let sr = self.ensure_session(&saved.id).await?;
                self.push_item(&saved.id, Inbox::note(role, true, TurnTrust::Owner));
                json!({"botId": saved.id, "host": sr.host, "sessionId": sr.session_id})
            }
            "bots.send" => {
                let bot_id = s("botId")?;
                let sid = s("sessionId")?;
                let text = a["text"].as_str().unwrap_or("").to_string();
                self.send_owner_message(&bot_id, &sid, text, a["images"].clone(), a["readSessions"].clone(), a["queue"].as_bool().unwrap_or(true)).await?;
                Value::Null
            }
            "bots.confirmChange" => {
                let bot_id = s("botId")?;
                let id = s("id")?;
                let p = {
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(bot_id.clone()).or_default();
                    if rt.pending.as_ref().map(|p| p.id.as_str()) != Some(id.as_str()) {
                        return Err(AppError::coded(
                            error_codes::CONFLICT,
                            "bots.changeAlreadyHandled",
                            "This configuration change has already been handled",
                        )
                        .into());
                    }
                    rt.pending.take().unwrap()
                };
                if a["approve"].as_bool().unwrap_or(false) {
                    let (_, pending) = self.apply_config(p.config, &p.instances, "bot").await?;
                    self.push(&bot_id, format!("<owner event=\"change-approved\" summary=\"{}\">The owner approved your configuration change ({}); it is saved.{}</owner>", attr(&p.summary), p.summary, secrets_note(&pending)), true);
                } else {
                    self.push(&bot_id, format!("<owner event=\"change-declined\" summary=\"{}\">The owner declined your configuration change ({}); nothing changed.</owner>", attr(&p.summary), p.summary), true);
                }
                Value::Null
            }
            "connectors.staged" => {
                let token = s("token")?;
                let staged = self.staged.lock().unwrap();
                let st = staged.get(&token).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "connector.installExpired",
                        "Installation session expired; please select the connector package again",
                    )
                })?;
                self.describe_staged(&token, st)
            }
            "bots.runRoutine" => {
                let b = self.store.bot(&s("botId")?)?;
                if !b.config.enabled {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "bots.pausedEnableFirst",
                        "Bot is paused; enable it first before running",
                    )
                    .into());
                }
                let rid = s("routineId")?;
                let r = b.config.routines.iter().find(|r| r.id == rid).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "bots.routineNotFound",
                        "Routine not found",
                    )
                })?;
                json!(self.start_routine(&b.config, r, true)?)
            }
            "bots.routineRuns" => {
                let limit = a["limit"].as_u64().unwrap_or(20).min(100) as usize;
                json!(self.store.runs(&s("botId")?, a["routineId"].as_str(), limit)?)
            }
            "bots.fillSecrets" => {
                let bot_id = s("botId")?;
                let iid = s("instanceId")?;
                let b = self.store.bot(&bot_id)?;
                let cards = self.secret_cards(&b.config);
                let card = cards.iter().find(|c| c["instanceId"] == iid.as_str()).ok_or_else(|| {
                    AppError::coded(
                        error_codes::CONFLICT,
                        "connector.noSecretsNeeded",
                        "This connector instance no longer needs any secrets",
                    )
                })?;
                let allowed: Vec<&str> = card["fields"].as_array().into_iter().flatten().filter_map(|f| f["key"].as_str()).collect();
                let mut inst = self.store.instances()?.into_iter().find(|i| i.id == iid).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "connector.instanceNotFound",
                        "Connector instance not found",
                    )
                })?;
                let m = self.manifest(&inst.connector_id).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "connector.notFound",
                        format!("Connector not found: {}", inst.connector_id),
                    )
                    .param("id", inst.connector_id.as_str())
                })?;
                let mut filled = vec![];
                for (k, v) in a["values"].as_object().into_iter().flatten() {
                    let v = v.as_str().unwrap_or("").trim();
                    if v.is_empty() || v == connectors::MASK {
                        continue;
                    }
                    if !allowed.contains(&k.as_str()) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "connector.secretFieldNotAllowed",
                            format!("Field {k} cannot be filled here"),
                        )
                        .param("field", k.as_str())
                        .into());
                    }
                    inst.config[k] = json!(v);
                    filled.push(k.clone());
                }
                if filled.is_empty() {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.secretRequired",
                        "Please enter a secret value",
                    )
                    .into());
                }
                // Filled in from the card: the configuration is meant to run once it is complete
                let complete = connectors::validate_config(&m.config, &inst.config, true).is_ok();
                if complete {
                    inst.enabled = true;
                }
                let name = inst.name.clone();
                self.save_instance(inst).await?;
                self.bots.lock().unwrap().entry(bot_id.clone()).or_default().secret_requests.retain(|r| r.instance_id != iid);
                let state = if complete { "it is enabled now" } else { "it still misses other settings and stays disabled" };
                let text = format!("<owner event=\"secret-filled\" name=\"{}\">The owner entered {} for the connector configuration \"{name}\" ({iid}); {state}. You never see the values.</owner>", attr(&name), filled.join(", "));
                self.push_item(&bot_id, Inbox::note(text, true, TurnTrust::Owner));
                self.changed();
                json!({"enabled": complete})
            }
            "bots.dismissSecret" => {
                let bot_id = s("botId")?;
                let id = s("id")?;
                let gone = {
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(bot_id.clone()).or_default();
                    let n = rt.secret_requests.len();
                    rt.secret_requests.retain(|r| r.id != id);
                    n != rt.secret_requests.len()
                };
                if gone {
                    self.push(&bot_id, "<owner event=\"secret-dismissed\">The owner dismissed your request for a secret.</owner>".into(), false);
                    self.changed();
                }
                Value::Null
            }
            "bots.approve" => self.decide(&s("id")?, a["approve"].as_bool().unwrap_or(false), a["text"].as_str().map(str::to_string)).await?,
            "bots.approvals" => {
                let state = a["state"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::parse::<ApprovalState>)
                    .transpose()?;
                let limit = a["limit"].as_u64().unwrap_or(50).min(200) as usize;
                json!(self.store.approvals(a["botId"].as_str(), state, limit)?)
            }
            "bots.events" => {
                let disposition = a["disposition"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::parse::<EventDisposition>)
                    .transpose()?;
                let limit = a["limit"].as_u64().unwrap_or(100).min(500) as usize;
                json!(self.store.events(&s("id")?, a["before"].as_i64(), limit, disposition)?)
            }
            "bots.stats" => {
                let id = s("id")?;
                let c = self.store.bot(&id)?.config;
                let mut v = stats(&self.store, &id, c.budget.tasks_per_day, a["days"].as_u64().unwrap_or(14).clamp(1, 90) as i64)?;
                v["tokensPerDay"] = json!(c.budget.tokens_per_day);
                v["tokensToday"] = json!(self.tokens_on(&id, &local_day(now_ms())));
                v
            }
            "bots.prompts" => json!(self.store.prompts(&s("id")?)?),
            "bots.memories" => {
                let id = s("id")?;
                let scope = a["scope"].as_str();
                json!(self.store.memories(&id, scope)?)
            }
            "bots.saveMemory" => {
                let bot_id = s("botId")?;
                let b = self.store.bot(&bot_id)?;
                let scope = resolve_memory_scope(&b.config, &a["scope"])?;
                let saved = self.store.save_memory(&bot_id, a["id"].as_str(), &scope, &s("content")?, "owner", now_ms())?;
                self.push_trusted(
                    &bot_id,
                    format!(
                        "<owner event=\"memory-updated\" summary=\"{}\">The owner saved a memory [{}] ({}): {}</owner>",
                        attr(&truncate(&saved.content, 120)),
                        saved.id,
                        if saved.scope.is_empty() { "global" } else { &saved.scope },
                        saved.content
                    ),
                    false,
                    TurnTrust::Owner,
                );
                json!(saved)
            }
            "bots.deleteMemory" => {
                let bot_id = s("botId")?;
                let mid = s("id")?;
                let old = self.store.memory(&mid).ok().filter(|m| m.bot_id == bot_id);
                if self.store.delete_memory(&bot_id, &mid)? {
                    let detail = old.map(|m| m.content).unwrap_or_else(|| mid.clone());
                    self.push_trusted(
                        &bot_id,
                        format!(
                            "<owner event=\"memory-updated\" summary=\"{}\">The owner deleted memory [{}]: {}</owner>",
                            attr(&truncate(&detail, 120)),
                            mid,
                            detail
                        ),
                        false,
                        TurnTrust::Owner,
                    );
                }
                Value::Null
            }
            "bots.saveNotes" => {
                self.store.set_notes(&s("id")?, &s("notes")?)?;
                Value::Null
            }
            "bots.resolve" => {
                self.store.resolve_attention(a["id"].as_str(), a["taskId"].as_str(), now_ms())?;
                if let Some(b) = a["botId"].as_str() {
                    self.store.resolve_bot_attention(b, now_ms())?;
                }
                Value::Null
            }
            "tasks.events" => {
                let t = self.store.task(&s("id")?)?;
                json!(t.event_ids.iter().filter_map(|id| self.store.event(id).ok()).collect::<Vec<_>>())
            }
            "tasks.list" => json!(self.store.tasks(a["botId"].as_str(), a["limit"].as_u64().unwrap_or(100) as usize)?),
            "tasks.stop" => {
                self.stop_task(&s("id")?, None).await?;
                Value::Null
            }
            "tasks.markDone" => {
                let id = s("id")?;
                let t = self
                    .store
                    .update_task(&id, |fresh| {
                        fresh.state = TaskState::Done;
                        fresh.ended_at.get_or_insert(now_ms());
                        Ok(Some(fresh.clone()))
                    })?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.taskNotFound",
                            format!("Task not found: {id}"),
                        )
                        .param("id", id.as_str())
                    })?;
                self.store.resolve_attention(None, Some(&t.id), now_ms())?;
                self.release_task_desktop(&t).await;
                self.start_queued_for_host(&t.bot_id, &t.host).await;
                Value::Null
            }
            "tasks.continue" => {
                let id = s("id")?;
                let mut t = self
                    .store
                    .update_task(&id, |fresh| {
                        if fresh.state != TaskState::NeedsYou {
                            return Err(AppError::coded(
                                error_codes::CONFLICT,
                                "bots.taskNotWaiting",
                                "Only a task waiting for your attention can be continued",
                            )
                            .into());
                        }
                        fresh.manual = false;
                        Ok(Some(fresh.clone()))
                    })?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.taskNotFound",
                            format!("Task not found: {id}"),
                        )
                        .param("id", id.as_str())
                    })?;
                let pending_brief = t.spec["pendingBrief"].as_bool().unwrap_or(false);
                let msg = if pending_brief {
                    String::new()
                } else {
                    "<owner event=\"task-continued\">The owner handled what this task was waiting for and asked you to continue. If you are using desktop tools, read the current window state again before acting.</owner>".to_string()
                };
                self.send_to_task(&mut t, msg).await?;
                self.push(
                    &t.bot_id,
                    format!("<owner event=\"task-continued\" summary=\"{}\">The owner handled what task \"{}\" ({}) was waiting for and resumed it.</owner>", attr(&t.title), t.title, t.id),
                    false,
                );
                Value::Null
            }
            "tasks.answer" => {
                let mut t = self.store.task(&s("id")?)?;
                if t.state != TaskState::NeedsYou {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "bots.taskNotWaitingDecision",
                        "Only a task waiting for your decision can be answered",
                    )
                    .into());
                }
                if t.manual {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "bots.taskTakenOverManually",
                        "You have taken over this task manually; reply directly in the task session",
                    )
                    .into());
                }
                let pending_brief = t.spec["pendingBrief"].as_bool().unwrap_or(false);
                if pending_brief {
                    // Desktop-locked tasks wait for unlock + initial brief rather than a text decision
                    self.send_to_task(&mut t, String::new()).await?;
                    self.push(
                        &t.bot_id,
                        format!("<owner event=\"task-continued\" summary=\"{}\">The owner unlocked the host desktop and resumed task \"{}\" ({}).</owner>", attr(&t.title), t.title, t.id),
                        false,
                    );
                    return Ok(Value::Null);
                }
                let answer = a["answer"].as_str().map(str::trim).unwrap_or("").to_string();
                if answer.is_empty() {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.answerRequired",
                        "Please choose an option or enter an answer first",
                    )
                    .into());
                }
                if t.last_report.as_ref().and_then(|r| r["answered"].as_str()).is_some_and(|x| !x.is_empty()) {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "bots.questionAlreadyAnswered",
                        "An answer has already been submitted and is being processed",
                    )
                    .into());
                }
                let summary_attr = attr(&truncate(&answer, 120));
                if t.mode() == "repo" {
                    // Case B: a read-only repo task may need the Bot to upgrade it in place to worktree,
                    // continue read-only inspection, or close the task
                    let bot = self.store.bot(&t.bot_id)?;
                    if !bot.config.enabled {
                        return Err(AppError::coded(
                            error_codes::CONFLICT,
                            "bots.pausedBeforeDecision",
                            "Bot is paused; enable it before submitting your decision",
                        )
                        .into());
                    }
                    // Mark answered atomically so the UI hides the decision card and rejects duplicate clicks
                    let answer_saved = answer.clone();
                    let t = self
                        .store
                        .update_task(&t.id, move |fresh| {
                            if fresh.state != TaskState::NeedsYou {
                                return Err(AppError::coded(
                                    error_codes::CONFLICT,
                                    "bots.taskNotWaitingDecision",
                                    "Only a task waiting for your decision can be answered",
                                )
                                .into());
                            }
                            if fresh.manual {
                                return Err(AppError::coded(
                                    error_codes::CONFLICT,
                                    "bots.taskTakenOverManually",
                                    "You have taken over this task manually; reply directly in the task session",
                                )
                                .into());
                            }
                            if fresh.last_report.as_ref().and_then(|r| r["answered"].as_str()).is_some_and(|x| !x.is_empty()) {
                                return Err(AppError::coded(
                                    error_codes::CONFLICT,
                                    "bots.questionAlreadyAnswered",
                                    "An answer has already been submitted and is being processed",
                                )
                                .into());
                            }
                            if let Some(r) = fresh.last_report.as_mut().and_then(Value::as_object_mut) {
                                r.insert("answered".into(), json!(answer_saved));
                            } else {
                                fresh.last_report = Some(json!({"state": "blocked", "answered": answer_saved, "at": now_ms()}));
                            }
                            Ok(Some(fresh.clone()))
                        })?
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::NOT_FOUND,
                                "bots.taskNotFound",
                                format!("Task not found: {}", t.id),
                            )
                            .param("id", t.id.as_str())
                        })?;
                    self.store.resolve_attention(None, Some(&t.id), now_ms())?;
                    self.push_trusted(
                        &t.bot_id,
                        format!(
                            "<owner event=\"task-answered\" task=\"{}\" summary=\"{summary_attr}\">The owner answered task \"{}\" ({}, mode: repo): {answer}\n\
                             If code edits are now confirmed, call send_task(task_id: \"{}\", mode: \"worktree\", text: \"...\") to upgrade this same task in place; \
                             if only read-only follow-up is needed, call send_task without mode; if nothing more is needed, call close_task.</owner>",
                            t.id, t.title, t.id, t.id
                        ),
                        true,
                        TurnTrust::Review,
                    );
                } else {
                    // Case A: worktree or scratch task resumes directly with the owner's answer
                    self.send_to_task(
                        &mut t,
                        format!("<owner event=\"task-answered\" summary=\"{summary_attr}\">The owner answered your question: {answer}</owner>"),
                    )
                    .await?;
                    self.push_trusted(
                        &t.bot_id,
                        format!(
                            "<owner event=\"task-answered\" task=\"{}\" summary=\"{summary_attr}\">The owner answered task \"{}\" ({}): {answer}</owner>",
                            t.id, t.title, t.id
                        ),
                        false,
                        TurnTrust::Review,
                    );
                }
                Value::Null
            }
            "tasks.manual" | "tasks.handBack" => {
                let id = s("id")?;
                let manual = cmd == "tasks.manual";
                let t = self
                    .store
                    .update_task(&id, |fresh| {
                        fresh.manual = manual;
                        Ok(Some(fresh.clone()))
                    })?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.taskNotFound",
                            format!("Task not found: {id}"),
                        )
                        .param("id", id.as_str())
                    })?;
                if cmd == "tasks.handBack" {
                    self.push(&t.bot_id, format!("<handback task=\"{}\">The owner handed this task back to you.</handback>", t.id), true);
                }
                Value::Null
            }
            "tasks.retry" => {
                let id = s("id")?;
                self.store.update_task(&id, |fresh| {
                    if fresh.active() {
                        return Err(AppError::coded(
                            error_codes::CONFLICT,
                            "bots.taskStillActive",
                            "Task is still in progress",
                        )
                        .into());
                    }
                    fresh.state = TaskState::Queued;
                    fresh.hold = false;
                    fresh.ended_at = None;
                    fresh.cleaned_at = None;
                    fresh.session_id = None;
                    fresh.worktree = None;
                    fresh.created_at = now_ms();
                    Ok(Some(()))
                })?;
                json!(self.try_start(&id).await?)
            }
            "tasks.cleanup" => {
                let mut t = self.store.task(&s("id")?)?;
                if !t.state.is_terminal() {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "bots.taskCleanupEndedOnly",
                        "Only ended tasks can be cleaned up",
                    )
                    .into());
                }
                let kept = !self.drop_worktree(&mut t).await;
                self.clean_task(&mut t).await;
                self.changed();
                json!({"worktreeKept": kept})
            }
            "tasks.removeWorktree" => {
                let t = self.store.task(&s("id")?)?;
                let path = t.worktree.as_ref().and_then(|w| w["path"].as_str()).map(str::to_string).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "bots.taskNoWorktree",
                        "This task does not have a worktree",
                    )
                })?;
                if t.active() {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "bots.taskStopBeforeRemoveWorktree",
                        "Task is still in progress; stop it first",
                    )
                    .into());
                }
                // The task's tool process runs inside the worktree; on Windows its directory can't be deleted while it lives
                if let Some(sid) = &t.session_id {
                    let _ = self.rpc(&t.host, "session.kill", json!({"sessionId": sid})).await;
                }
                let args = json!({"path": path, "force": a["force"].as_bool().unwrap_or(false)});
                if self.rpc(&t.host, "git.worktreeRemove", args.clone()).await.is_err() {
                    // Child processes may take a moment to let go of the directory
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    self.rpc(&t.host, "git.worktreeRemove", args).await?;
                }
                self.store.update_task(&t.id, |fresh| {
                    fresh.worktree = None;
                    Ok(Some(()))
                })?;
                Value::Null
            }
            "connectors.list" => {
                let health = self.health.lock().unwrap().clone();
                json!({"connectors": self.manifests(), "health": health, "disabled": self.disabled_plugins(), "wasm": self.wasm.is_some()})
            }
            "connectors.inspect" => self.inspect(&a).await?,
            "connectors.install" => {
                let token = s("token")?;
                let staged = self.staged.lock().unwrap().remove(&token).ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "connector.installExpired",
                        "Installation session expired; please select the connector package again",
                    )
                })?;
                json!(self.install(staged).await?)
            }
            "connectors.uninstall" => {
                let id = s("id")?;
                let _connector_guard = self.lock_connector(&id).await;
                let wasm = self.wasm.clone().ok_or_else(|| {
                    AppError::coded(
                        error_codes::UNSUPPORTED,
                        "connector.runtimeNotStarted",
                        "Connector runtime is not running",
                    )
                })?;
                if wasm.installed(&id).is_none() {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.uninstallInstalledOnly",
                        "Only installed connectors can be uninstalled",
                    )
                    .into());
                }
                if wasm.is_bundled(&id) {
                    return Err(AppError::coded(
                        error_codes::FORBIDDEN,
                        "connector.bundledCannotUninstall",
                        "Built-in app connectors cannot be uninstalled; disable it instead if unused",
                    )
                    .into());
                }
                let instances: Vec<Instance> = self.store.instances()?.into_iter().filter(|i| i.connector_id == id).collect();
                for i in &instances {
                    self.stop_instance(&i.id);
                }
                wasm.unload(&id);
                let _ = std::fs::remove_dir_all(wasm.dir().join(&id));
                if !a["keepData"].as_bool().unwrap_or(false) {
                    for i in &instances {
                        self.store.purge_instance(&i.id)?;
                        self.prune_instance(&i.id)?;
                    }
                }
                self.refresh_prompts().await;
                Value::Null
            }
            "connectors.setEnabled" => {
                let id = s("id")?;
                let enabled = a["enabled"].as_bool().unwrap_or(true);
                let _connector_guard = self.lock_connector(&id).await;
                let mut off = self.disabled_plugins();
                off.retain(|x| *x != id);
                if !enabled {
                    off.push(id.clone());
                }
                self.store.kv_set(APP_KV, "disabledPlugins", Some(&serde_json::to_string(&off)?))?;
                for i in self.store.instances()?.into_iter().filter(|i| i.connector_id == id) {
                    if enabled && i.enabled {
                        self.start_instance(&i);
                    } else {
                        self.stop_instance(&i.id);
                    }
                }
                self.refresh_prompts().await;
                Value::Null
            }
            "connectors.tools" | "connectors.callTool" => {
                let inst = self.instance(&s("instanceId")?).ok_or_else(|| {
                    AppError::coded(
                        error_codes::DISCONNECTED,
                        "connector.notRunning",
                        "This connector instance is not running",
                    )
                })?;
                if cmd == "connectors.tools" {
                    json!(blocking(move || inst.tools()).await?)
                } else {
                    // The owner trying a tool by hand: runs whatever the Bot's mode is
                    let (name, input) = (s("name")?, a["input"].clone());
                    json!(blocking(move || inst.call_tool(&name, &input)).await??)
                }
            }
            "connectors.outbox" => json!(self.store.outbox(
                a["instanceId"].as_str(),
                a["botId"].as_str(),
                a["limit"].as_u64().unwrap_or(50).min(500) as usize
            )?),
            "connectors.instances" => self.instances_view()?,
            "connectors.saveInstance" => {
                let i: Instance = serde_json::from_value(a["instance"].clone()).map_err(|e| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.invalidInstance",
                        format!("Invalid connector instance configuration: {e}"),
                    )
                    .param("cause", e.to_string())
                })?;
                json!(self.save_instance(i).await?)
            }
            "connectors.deleteInstance" => {
                let id = s("id")?;
                self.stop_instance(&id);
                self.store.delete_instance(&id)?;
                self.prune_instance(&id)?;
                self.refresh_prompts().await;
                Value::Null
            }
            _ => return Err(AppError::method_not_found(cmd).into()),
        };
        // Reads must not announce a change: the frontend refetches `bots.list` on `bots.changed`
        const READS: &[&str] = &[
            "bots.list", "bots.hosts", "bots.get", "bots.defaults", "bots.preview", "bots.events", "bots.stats", "bots.prompts", "bots.memories", "bots.routineRuns", "bots.approvals", "connectors.staged", "tasks.list", "tasks.events", "connectors.list",
            "connectors.instances", "connectors.inspect", "connectors.outbox", "connectors.tools", "connectors.callTool",
        ];
        if !READS.contains(&cmd) {
            self.changed();
        }
        Ok(r)
    }

    fn list(&self) -> Result<Value> {
        let pending: HashMap<String, Value> = self
            .bots
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, r)| r.pending.as_ref().map(|p| (id.clone(), json!({"id": p.id, "summary": p.summary, "items": p.items}))))
            .collect();
        let attention = self.store.attention(None)?;
        let approvals = self.store.approvals(None, Some(ApprovalState::Pending), 500)?;
        let today = local_day(now_ms());
        let mut out = vec![];
        for b in self.store.bots()? {
            let id = b.config.id.clone();
            let (state, error, waiting, context) = {
                let bots = self.bots.lock().unwrap();
                let rt = bots.get(&id);
                let state = match rt {
                    _ if !b.config.enabled => "disabled",
                    Some(r) if r.starting => "starting",
                    Some(r) if r.error.is_some() => "error",
                    Some(r) if r.compacting => "compacting",
                    Some(r) => match r.status.as_deref() {
                        Some("running" | "starting" | "waiting-permission") => "running",
                        Some("error") => "error",
                        _ => "idle",
                    },
                    None => "idle",
                };
                (
                    state,
                    rt.and_then(|r| r.error.clone()),
                    rt.map(|r| r.inbox.iter().filter(|i| i.wake).count()).unwrap_or(0),
                    rt.and_then(|r| r.context),
                )
            };
            let mut tasks = self.store.tasks(Some(&id), 200)?;
            // Active ones first, then the latest 20 that ended
            tasks.sort_by_key(|t| (!t.active(), -t.created_at));
            let ended = tasks.iter().filter(|t| !t.active()).count();
            if ended > 20 {
                let keep = tasks.len() - (ended - 20);
                tasks.truncate(keep);
            }
            // Latest run per routine
            let mut last_runs = serde_json::Map::new();
            for r in self.store.runs(&id, None, 200)? {
                last_runs.entry(r.routine_id.clone()).or_insert_with(|| json!(r));
            }
            out.push(json!({
                "config": b.config,
                "session": b.session,
                "state": state,
                "error": error,
                "waiting": waiting,
                "context": context,
                "attention": attention.iter().filter(|a| a.bot_id == id).collect::<Vec<_>>(),
                "pendingChange": pending.get(&id),
                "approvals": approvals.iter().filter(|a| a.bot_id == id).collect::<Vec<_>>(),
                "secrets": self.secret_cards(&b.config),
                "lastRuns": last_runs,
                "tokensToday": self.tokens_on(&id, &today),
                "tasks": tasks,
            }));
        }
        Ok(json!({"bots": out, "clientId": self.identity.client_id}))
    }

    /// Save a connector configuration and start or stop it; returns its id. A disabled one may still miss required
    /// settings (one a Bot created, waiting for the owner's secrets)
    pub(super) async fn save_instance(&self, mut i: Instance) -> Result<String> {
        let m = self.manifest(&i.connector_id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "connector.notFound",
                format!("Connector not found: {}", i.connector_id),
            )
            .param("id", i.connector_id.as_str())
        })?;
        if m.singleton {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "connector.singletonOnlyOne",
                "This connector supports only a single instance",
            )
            .into());
        }
        if i.id.is_empty() {
            i.id = short_id(&i.connector_id.replace('-', ""));
        }
        if i.id == APP_INSTANCE {
            return Err(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "connector.instanceIdReserved",
                "Connector instance id is already reserved",
            )
            .into());
        }
        let old = self.store.instances()?.into_iter().find(|x| x.id == i.id).map(|x| x.config).unwrap_or(json!({}));
        connectors::keep_secrets(&m.config, &mut i.config, &old)?;
        connectors::validate_config(&m.config, &i.config, i.enabled)?;
        if i.connector_id == builtin::CRON {
            connectors::cron::Cron::parse(i.config["schedule"].as_str().unwrap_or(""))?;
        }
        i.name = i.name.trim().to_string();
        if i.name.is_empty() {
            i.name = if !m.name.en.is_empty() { m.name.en.clone() } else { m.name.zh.clone() };
        }
        self.store.save_instance(&i, now_ms())?;
        if i.enabled {
            self.start_instance(&i);
        } else {
            self.stop_instance(&i.id);
        }
        self.refresh_prompts().await;
        Ok(i.id)
    }

    /// Save a configuration; returns it. New prompt text becomes a new revision
    pub(super) async fn save(&self, c: BotConfig, origin: &str) -> Result<BotConfig> {
        self.save_with(c, origin, true).await
    }

    /// `start`: start the session of an enabled Bot in the background
    pub(super) async fn save_with(&self, c: BotConfig, origin: &str, start: bool) -> Result<BotConfig> {
        let _guard = self.save_lock.lock().await;
        self.save_locked(c, origin, start).await
    }

    async fn save_mut_with(&self, bot_id: &str, origin: &str, start: bool, edit: impl FnOnce(&mut BotConfig) -> Result<()>) -> Result<BotConfig> {
        let _guard = self.save_lock.lock().await;
        let mut c = self.store.bot(bot_id)?.config;
        edit(&mut c)?;
        self.save_locked(c, origin, start).await
    }

    async fn save_locked(&self, c: BotConfig, origin: &str, start: bool) -> Result<BotConfig> {
        let saved = self.store.save_bot_tx(c, origin, now_ms(), || short_id("bot"))?;
        let c = saved.config;
        let old = saved.old;
        let sops_delta = old
            .as_ref()
            .filter(|o| o.session.is_some())
            .and_then(|o| prompt::format_sops_delta(&o.config.sops, &c.sops));
        let need_ensure = old.as_ref().map_or(true, |o| {
            !o.config.enabled
                || o.session.is_none()
                || o.config.bot != c.bot
                || o.config.name != c.name
                || self.bot_prompt(&o.config) != self.bot_prompt(&c)
        });
        if c.enabled {
            if let Some((summary, body)) = sops_delta {
                self.push_trusted(
                    &c.id,
                    format!("<sops-updated summary=\"{}\">\n{body}\n</sops-updated>", attr(&summary)),
                    false,
                    TurnTrust::Owner,
                );
            }
        }
        // Moving the Bot to another host starts a new session there; drop the old Bot session so it doesn't linger
        if old.as_ref().is_some_and(|o| o.config.bot.host != c.bot.host) {
            if let Some(sr) = old.as_ref().and_then(|o| o.session.clone()) {
                let me = self.arc();
                tokio::spawn(async move {
                    let _ = me.rpc(&sr.host, "session.delete", json!({"sessionId": sr.session_id})).await;
                });
            }
            self.store.set_bot_session(&c.id, None)?;
        } else if let Some(sr) = old.as_ref().filter(|o| o.config.name != c.name).and_then(|o| o.session.clone()) {
            // A Bot names itself in its first reply: keep its session title in step
            let _ = self.rpc(&sr.host, "session.rename", json!({"sessionId": sr.session_id, "title": format!("Bot · {}", c.name)})).await;
        }
        if c.enabled && start && need_ensure {
            let me = self.arc();
            let id = c.id.clone();
            tokio::spawn(async move {
                let _ = me.ensure_session(&id).await;
            });
        }
        Ok(c)
    }

    /// Drop an instance from every Bot that picked it, so no config keeps a dangling id
    pub(super) fn prune_instance(&self, id: &str) -> Result<()> {
        for b in self.store.bots()? {
            let mut c = b.config;
            let before = (c.triggers.len(), c.notify.len(), c.allow.len());
            c.triggers.retain(|x| x != id);
            c.notify.retain(|x| x != id);
            c.allow.retain(|x| x.instance != id);
            if before != (c.triggers.len(), c.notify.len(), c.allow.len()) {
                self.store.save_bot(&c, now_ms())?;
            }
        }
        Ok(())
    }

    /// Read a package (`path` on this machine, `url`, or base64 `data`), check it, and keep it until confirmed
    async fn inspect(&self, a: &Value) -> Result<Value> {
        let wasm = self.wasm.clone().ok_or_else(|| {
            AppError::coded(
                error_codes::UNSUPPORTED,
                "connector.runtimeNotStarted",
                "Connector runtime is not running",
            )
        })?;
        let path = a["path"].as_str().map(str::to_string);
        let url = a["url"].as_str().map(str::to_string);
        let data = a["data"].as_str().map(str::to_string);
        let staged = blocking(move || -> Result<package::Staged> {
            let s = if let Some(p) = path {
                package::from_path(Path::new(&p))?
            } else if let Some(u) = url {
                package::from_zip(&package::download(&u)?)?
            } else if let Some(d) = data {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD.decode(d.trim()).map_err(|_| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.invalidPackageData",
                        "Invalid connector package data",
                    )
                })?;
                package::from_zip(&bytes)?
            } else {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.missingPackageSource",
                    "Missing package source parameter (path, url, or data)",
                )
                .into());
            };
            wasm.check(s.main()?)?;
            Ok(s)
        })
        .await??;
        self.stage(staged)
    }

    /// Keep a checked package until the owner confirms it; what the review shows
    pub(super) fn stage(&self, staged: package::Staged) -> Result<Value> {
        if self.wasm.as_ref().is_some_and(|w| w.is_bundled(&staged.manifest.id)) {
            return Err(AppError::coded(
                error_codes::FORBIDDEN,
                "connector.bundledCannotInstall",
                format!("\"{}\" is bundled with the app and updated alongside it, so it cannot be installed separately", staged.manifest.id),
            )
            .param("id", staged.manifest.id.as_str())
            .into());
        }
        let token = short_id("pkg");
        let v = self.describe_staged(&token, &staged);
        self.staged.lock().unwrap().insert(token, staged);
        Ok(v)
    }

    fn describe_staged(&self, token: &str, staged: &package::Staged) -> Value {
        let installed = self.wasm.as_ref().and_then(|w| w.installed(&staged.manifest.id));
        let added = package::added(&installed.as_ref().map(|m| m.permissions.clone()).unwrap_or_default(), &staged.manifest.permissions);
        json!({"token": token, "manifest": staged.manifest, "installed": installed, "added": added})
    }

    /// Install a confirmed package cleanly; rolls back the previous version and restarts old instances if loading fails
    pub(super) async fn install(&self, staged: package::Staged) -> Result<String> {
        let wasm = self.wasm.clone().ok_or_else(|| {
            AppError::coded(
                error_codes::UNSUPPORTED,
                "connector.runtimeNotStarted",
                "Connector runtime is not running",
            )
        })?;
        let id = staged.manifest.id.clone();
        let _connector_guard = self.lock_connector(&id).await;
        if wasm.is_bundled(&id) {
            return Err(AppError::coded(
                error_codes::FORBIDDEN,
                "connector.bundledCannotInstall",
                format!("\"{id}\" is bundled with the app and updated alongside it, so it cannot be installed separately"),
            )
            .param("id", id.as_str())
            .into());
        }
        let stage_dir = {
            let w = wasm.clone();
            let s = staged;
            blocking(move || package::stage_dir(&s, w.dir())).await??
        };
        let instances: Vec<Instance> = self.store.instances()?.into_iter().filter(|i| i.connector_id == id).collect();
        for i in &instances {
            self.stop_instance(&i.id);
        }
        let load_res: Result<()> = match blocking({
            let w = wasm.clone();
            let id_swap = id.clone();
            move || {
                let pending = package::swap_staged(stage_dir, &id_swap, w.dir())?;
                match w.load_verified(&pending.dest) {
                    Ok(_) => {
                        pending.commit();
                        Ok(())
                    }
                    Err(e) => {
                        if let Err(re) = pending.rollback() {
                            return Err(AppError::coded(
                                error_codes::INTERNAL,
                                "connector.installAndRollbackFailed",
                                format!("Failed to load new connector ({e:#}); rolling back the previous version also failed ({re:#})"),
                            )
                            .param_cause("cause", yi_client::error_detail(&e), format!("{e:#}"))
                            .param_cause("rollbackCause", yi_client::error_detail(&re), format!("{re:#}"))
                            .into());
                        }
                        Err(e)
                    }
                }
            }
        })
        .await
        {
            Ok(inner) => inner,
            Err(e) => Err(e),
        };
        for i in instances.iter().filter(|i| i.enabled) {
            self.start_instance(i);
        }
        load_res?;
        self.refresh_prompts().await;
        Ok(id)
    }
}
