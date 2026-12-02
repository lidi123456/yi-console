use super::helpers::{
    attr, blocking, bot_instances, clip, kit_dir, local_midnight, merge_patch, now_ms, resolve_memory_scope, resolve_spawn_location,
    scratch_dir, secret_keys, secrets_note, sensitive_changes, short_id, task_view, truncate,
};
use super::{Engine, Inbox, PendingChange, SecretRequest, TurnTrust, MAX_SOP_REVIEWS};
use crate::config::{Accept, BotConfig};
use crate::connectors::builtin::{self, APP_INSTANCE};
use crate::store::{ApprovalRow, BotRow, EventDisposition, EventRow, OutboxRow, TaskRow, TaskState};
use crate::tools::{self, BOT_SERVER, TASK_SERVER};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use yi_proto::{error_codes, AppError};

impl Engine {
    /// A `clientMcp.call` relayed by a host
    pub async fn client_mcp(&self, host: &str, params: Value) -> Result<Value> {
        let sid = params["sessionId"].as_str().unwrap_or("");
        let tool = params["tool"].as_str().unwrap_or("");
        let args = params["arguments"].clone();
        let r = match params["server"].as_str() {
            Some(BOT_SERVER) => {
                let bot = self
                    .store
                    .bots()?
                    .into_iter()
                    .find(|b| b.session.as_ref().is_some_and(|s| s.host == host && s.session_id == sid))
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.notBotSession",
                            "This session is not a Bot session",
                        )
                    })?;
                self.bot_tool(&bot, tool, args).await
            }
            Some(TASK_SERVER) => {
                let t = self
                    .store
                    .tasks(None, 10_000)?
                    .into_iter()
                    .find(|t| t.host == host && t.session_id.as_deref() == Some(sid))
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.notTaskSession",
                            "This session is not a task session",
                        )
                    })?;
                self.task_tool(&t.id, tool, args).await
            }
            _ => {
                let server = params["server"].as_str().map(str::to_string).unwrap_or_else(|| params["server"].to_string());
                Err(AppError::coded(
                    error_codes::METHOD_NOT_FOUND,
                    "bots.unknownMcp",
                    format!("Unknown MCP server: {server}"),
                )
                .param("server", server)
                .into())
            }
        };
        self.changed();
        Ok(match r {
            Ok(Value::String(s)) => json!({"content": [{"type": "text", "text": s}]}),
            Ok(v) => json!({"content": [{"type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default()}]}),
            Err(e) => json!({"isError": true, "content": [{"type": "text", "text": format!("{e:#}")}]}),
        })
    }

    pub(super) fn bot_event(&self, bot_id: &str, id: &str) -> Result<EventRow> {
        let e = self.store.event(id)?;
        if e.bot_id != bot_id {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "bots.eventNotFound",
                format!("Event not found: {id}"),
            )
            .param("id", id)
            .into());
        }
        Ok(e)
    }

    pub(super) async fn bot_tool(&self, bot: &BotRow, tool: &str, a: Value) -> Result<Value> {
        let (tool_owned, a) = crate::tools::unwrap_bot_call(tool, a)?;
        let tool = tool_owned.as_str();
        let c = &bot.config;
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        match tool {
            "spawn_task" => {
                let mut event_ids: Vec<String> = serde_json::from_value(a["event_ids"].clone()).unwrap_or_default();
                // No ids while this turn delivers trigger events: it is about those events, not an owner request
                if event_ids.is_empty() {
                    event_ids = self.bots.lock().unwrap().get(&c.id).map(|r| r.turn_events.clone()).unwrap_or_default();
                }
                let events: Vec<EventRow> = event_ids.iter().map(|id| self.bot_event(&c.id, id)).collect::<Result<_>>()?;
                let sop = match a["sop"].as_str().map(str::trim).filter(|x| !x.is_empty()) {
                    Some(q) => {
                        let Some(found) = c.find_sop(q) else {
                            let avail: Vec<String> = c.sops.iter().filter(|x| x.enabled).map(|x| format!("`{}` ({})", x.id, x.name)).collect();
                            if avail.is_empty() {
                                bail!("Unknown SOP \"{q}\"; no enabled SOPs are configured.");
                            }
                            bail!("Unknown SOP \"{q}\"; enabled SOPs: {}.", avail.join(", "));
                        };
                        if !found.enabled {
                            bail!("SOP `{}` (\"{}\") is disabled; omit `sop` or ask the owner to enable it.", found.id, found.name);
                        }
                        Some(found.clone())
                    }
                    None => None,
                };
                // Admission guards trigger events; the owner asking in the session directly is always carried out.
                // A task starts only in auto mode and only for explicit requests (addressed, a person, allowed sender)
                if !events.is_empty() && (c.accept != Accept::Auto || !events.iter().all(|e| self.explicit(c, e))) {
                    let why = if c.accept == Accept::Auto { "not an explicit request from an allowed sender" } else { "observe mode" };
                    let sop_note = sop.as_ref().map(|x| format!(" with SOP `{}`", x.id)).unwrap_or_default();
                    for mut e in events {
                        e.disposition = EventDisposition::Observed;
                        e.note = format!("would spawn task \"{}\"{sop_note} ({why})", s("title"));
                        let _ = self.store.update_event(&e);
                    }
                    return Ok(json!(format!(
                        "Not started ({why}): recorded what you would do; no task is running. Do not tell anyone a task is running."
                    )));
                }
                if c.budget.tasks_per_day > 0 {
                    if self.store.tasks_since(&c.id, local_midnight(0))? >= c.budget.tasks_per_day {
                        self.attention(&c.id, None, "Daily task limit reached", "normal");
                        bail!("Daily task budget used up ({}). Tell the owner if this is urgent.", c.budget.tasks_per_day);
                    }
                }
                let restricted = self.engine_turn(&c.id) || !event_ids.is_empty();
                let kind = match a["kind"].as_str().map(str::trim).filter(|k| !k.is_empty()) {
                    None | Some("work") => "work",
                    Some("connector") => "plugin",
                    Some(other) => bail!("Unknown kind \"{other}\"; use work or connector."),
                };
                // A connector is built in a scratch directory, never inside one of the owner's repositories
                let location = if kind == "plugin" {
                    json!({"mode": "scratch", "host": a["host"]})
                } else {
                    a.clone()
                };
                let (mode, host, ws_path) = resolve_spawn_location(c, &location, restricted)?;
                let ad_hoc = !ws_path.is_empty() && !c.workspaces.iter().any(|w| w.host == host && w.cwd == ws_path);
                let allowed = c.task_tools();
                let tool = match a["tool"].as_str().filter(|t| !t.is_empty()) {
                    Some(t) if allowed.contains(&t) => t.to_string(),
                    Some(t) => bail!("Tool \"{t}\" is not allowed for tasks; use one of: {}.", allowed.join(", ")),
                    None => c.task.tool.clone(),
                };
                let computer_use = a["computer_use"].as_bool().unwrap_or(false);
                if computer_use && !c.task.computer_use {
                    bail!("Computer use is not enabled for this Bot's tasks; ask the owner if they want `task.computerUse` turned on.");
                }
                // The configured model and effort belong to the default tool
                let default_tool = tool == c.task.tool;
                let task_id = short_id("task");
                let initial_cwd = if mode == "scratch" {
                    scratch_dir(&c.id, &task_id)
                } else {
                    ws_path.clone()
                };
                let mut spec = json!({
                    "mode": mode,
                    "kind": kind,
                    "tool": tool,
                    "model": a["model"].as_str().filter(|m| !m.is_empty()).map(str::to_string).or(if default_tool { c.task.model.clone() } else { None }),
                    "effort": if default_tool { c.task.effort.clone() } else { None },
                    "computerUse": computer_use,
                    "adHoc": ad_hoc,
                    "reviewCount": 0,
                    "note": truncate(&s("note"), 400),
                    "request": s("request"),
                });
                if let Some(slug) = a["branch_slug"].as_str().map(str::trim).filter(|x| !x.is_empty()) {
                    spec["branchSlug"] = json!(truncate(slug, 64));
                }
                if let Some(sop) = &sop {
                    spec["sop"] = json!(sop.id);
                    spec["sopName"] = json!(sop.name);
                    spec["sopVersion"] = json!(sop.version.max(1));
                }
                let mut t = TaskRow {
                    id: task_id,
                    bot_id: c.id.clone(),
                    host,
                    session_id: None,
                    state: TaskState::Queued,
                    title: truncate(&s("title"), 80),
                    event_ids: event_ids.clone(),
                    threads: events.iter().map(|e| e.thread.clone()).collect::<HashSet<_>>().into_iter().collect(),
                    cwd: initial_cwd,
                    workspace: ws_path,
                    worktree: None,
                    spec,
                    created_at: now_ms(),
                    ..Default::default()
                };
                // The requester's acknowledgement is queued with the task, so a crash can't lose it
                let ack_text = s("ack");
                let ack = events.first().filter(|_| !ack_text.trim().is_empty()).and_then(|e| self.ack_row(&t, e, ack_text.trim()));
                if let Some(o) = &ack {
                    t.spec["ack"] = json!(o.text);
                }
                let spawned: Vec<EventRow> = events
                    .into_iter()
                    .map(|mut e| {
                        e.disposition = EventDisposition::Spawned;
                        e.task_id = Some(t.id.clone());
                        e
                    })
                    .collect();
                self.store.spawn(&t, &spawned, ack.as_ref())?;
                self.changed();
                if let Some(o) = ack {
                    self.attempt(o).await;
                }
                let state = self.try_start(&t.id).await?;
                Ok(json!({"taskId": t.id, "state": state}))
            }
            "attach" => {
                let mut e = self.bot_event(&c.id, &s("event_id"))?;
                let t0 = self.bot_task(&c.id, &s("task_id"))?;
                let pending_brief0 = t0.spec["pendingBrief"].as_bool().unwrap_or(false);
                if !t0.manual && !pending_brief0 && t0.state.accepts_messages() && t0.session_id.is_some() {
                    self.check_task_desktop_ready(&t0).await?;
                }
                e.disposition = EventDisposition::Attached;
                e.task_id = Some(t0.id.clone());
                let mut t = self.store.attach_event_to_task(&e, &t0.id)?;
                let pending_brief = t.spec["pendingBrief"].as_bool().unwrap_or(false);
                if t.manual {
                    return Ok(json!("Recorded. The owner has taken over this task, so nothing was sent to it."));
                }
                if pending_brief {
                    // Included in the initial brief once the desktop is unlocked; try waking it now if already unlocked
                    if self.send_to_task(&mut t, String::new()).await.is_err() {
                        return Ok(json!("Recorded on the task; it will receive the event once the host's desktop is unlocked."));
                    }
                    return Ok(json!("ok"));
                }
                if t.state.accepts_messages() && t.session_id.is_some() {
                    self.send_to_task(&mut t, super::helpers::follow_up(&e)).await?;
                }
                Ok(json!("ok"))
            }
            "ignore" => {
                let ids: Vec<String> = serde_json::from_value(a["event_ids"].clone()).unwrap_or_default();
                for id in ids {
                    let mut e = self.bot_event(&c.id, &id)?;
                    e.disposition = EventDisposition::Ignored;
                    e.note = truncate(&s("reason"), 300);
                    self.store.update_event(&e)?;
                }
                Ok(json!("ok"))
            }
            "send_task" => {
                let mut t = self.bot_task(&c.id, &s("task_id"))?;
                if t.manual {
                    bail!("The owner has taken over this task; send nothing until they hand it back.");
                }
                if !t.state.accepts_messages() || t.session_id.is_none() {
                    bail!("The task has ended.");
                }
                if let Some(m) = a["mode"].as_str().map(str::trim).filter(|x| !x.is_empty()) {
                    if m != "worktree" {
                        bail!("send_task only supports mode=\"worktree\" to upgrade a read-only `repo` task in place.");
                    }
                    let res = self.upgrade_task_to_worktree(c, &mut t, &s("text")).await?;
                    return Ok(res);
                }
                if t.state == TaskState::Reviewing {
                    if let Some(updated) = self.store.update_task(&t.id, |fresh| {
                        if fresh.state != TaskState::Reviewing {
                            return Ok(None);
                        }
                        let count = fresh.spec["reviewCount"].as_u64().unwrap_or(0) + 1;
                        fresh.spec["reviewCount"] = json!(count);
                        Ok(Some(fresh.clone()))
                    })? {
                        t = updated;
                    }
                }
                self.send_to_task(&mut t, format!("<bot-message>\n{}\n</bot-message>", s("text"))).await?;
                Ok(json!("ok"))
            }
            "accept_ready" => {
                let t = self.bot_task(&c.id, &s("task_id"))?;
                if t.state == TaskState::Ready {
                    return Ok(json!("Already ready for the owner."));
                }
                if t.state != TaskState::Reviewing {
                    bail!("Task is {}; only a `reviewing` task can be approved with accept_ready.", t.state);
                }
                let notify = a["notify"].as_bool().unwrap_or(true);
                let note = a["summary"].as_str().map(str::trim).filter(|x| !x.is_empty());
                self.promote_reviewing_to_ready(&t.id, notify, note).await?;
                Ok(json!("Promoted to ready for the owner."))
            }
            "task_status" => Ok(task_view(&self.bot_task(&c.id, &s("task_id"))?)),
            "list_tasks" => {
                let active_only = a["active_only"].as_bool().unwrap_or(true);
                let list: Vec<Value> = self
                    .store
                    .tasks(Some(&c.id), 50)?
                    .iter()
                    .filter(|t| !active_only || t.state.accepts_messages())
                    .map(task_view)
                    .collect();
                Ok(json!(list))
            }
            "stop_task" => {
                self.stop_task(&s("task_id"), Some(&c.id)).await?;
                Ok(json!("stopped"))
            }
            "close_task" => {
                let t0 = self.bot_task(&c.id, &s("task_id"))?;
                let next_state = match s("result").as_str() {
                    "done" => TaskState::Done,
                    "failed" => TaskState::Failed,
                    _ => bail!("result must be done or failed"),
                };
                if !t0.state.can_bot_close() {
                    bail!("The task is {}; only a working, blocked, reviewing or ready task can be closed.", t0.state);
                }
                if t0.manual {
                    bail!("The owner has taken over this task; leave it to them.");
                }
                if self.task_busy.lock().unwrap().get(&t0.id).copied().unwrap_or(false) {
                    bail!("The task is still running; wait for its report, or stop it with stop_task.");
                }
                let summary = s("summary");
                let t = self
                    .store
                    .update_task(&t0.id, |fresh| {
                        if !fresh.state.can_bot_close() {
                            bail!("The task is {}; only a working, blocked, reviewing or ready task can be closed.", fresh.state);
                        }
                        if fresh.manual {
                            bail!("The owner has taken over this task; leave it to them.");
                        }
                        fresh.state = next_state;
                        fresh.ended_at = Some(now_ms());
                        fresh.last_report = Some(json!({"state": next_state, "summary": summary, "by": "bot", "at": now_ms()}));
                        Ok(Some(fresh.clone()))
                    })?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "bots.taskNotFound",
                            format!("Task not found: {}", t0.id),
                        )
                        .param("id", t0.id.as_str())
                    })?;
                self.store.resolve_attention(None, Some(&t.id), now_ms())?;
                self.release_task_desktop(&t).await;
                self.start_queued_for_host(&c.id, &t.host).await;
                self.changed();
                Ok(json!(format!("Closed as {next_state}.")))
            }
            "reply" => {
                let mut e = self.bot_event(&c.id, &s("event_id"))?;
                if c.accept != Accept::Auto {
                    e.note = format!("would reply: {}", truncate(&s("text"), 300));
                    self.store.update_event(&e)?;
                    return Ok(json!("Observe mode: the reply was recorded, not sent."));
                }
                if c.approval.reply && self.engine_turn(&c.id) {
                    e.note = format!("reply drafted for approval: {}", truncate(&s("text"), 300));
                    self.store.update_event(&e)?;
                    return self.draft(
                        c,
                        ApprovalRow {
                            kind: "reply".into(),
                            instance_id: e.instance_id.clone(),
                            event_id: Some(e.id.clone()),
                            thread: e.thread.clone(),
                            reply_to: Some(e.key.clone()),
                            text: s("text"),
                            ..Default::default()
                        },
                    );
                }
                let o = self
                    .send_out(OutboxRow {
                        key: format!("reply:{}:{:x}", e.id, now_ms()),
                        instance_id: e.instance_id.clone(),
                        kind: "reply".into(),
                        bot_id: Some(c.id.clone()),
                        thread: e.thread.clone(),
                        reply_to: Some(e.key.clone()),
                        text: s("text"),
                        ..Default::default()
                    })
                    .await;
                Ok(json!(match o.state.as_str() {
                    "sent" => "sent".to_string(),
                    "gone" => "The conversation no longer accepts replies.".to_string(),
                    _ => format!("Not sent yet ({}); it will be retried automatically.", o.error.unwrap_or_default()),
                }))
            }
            "notify_human" => {
                let urgency = a["urgency"].as_str().filter(|u| ["low", "normal", "high"].contains(u)).unwrap_or("normal");
                let task = a["task_id"].as_str().filter(|t| !t.is_empty());
                self.attention(&c.id, task, &s("text"), urgency);
                Ok(json!("The owner was notified."))
            }
            "read_event" => Ok(serde_json::to_value(self.bot_event(&c.id, &s("event_id"))?)?),
            "read_thread" => self.read_thread(&c.id, &s("event_id"), a["cursor"].as_str()).await,
            "connector_tools" => {
                let mut out = vec![];
                for id in self.tool_instances(c) {
                    if let Some(inst) = self.instance(&id) {
                        let tools = blocking(move || inst.tools()).await?;
                        out.push(json!({"instance": id, "tools": tools}));
                    }
                }
                Ok(json!(out))
            }
            "connector_call" => {
                let id = s("instance");
                if !self.tool_instances(c).contains(&id) {
                    bail!("This Bot has no connector instance {id} with tools.");
                }
                let inst = self.instance(&id).ok_or_else(|| anyhow!("The connector instance is not running."))?;
                let name = s("name");
                // Observe and off modes don't act on the outside world: only read-only tools run. In auto mode a
                // changing call from a turn the owner didn't start waits for approval when the Bot is set up so
                let drafted = c.accept == Accept::Auto && c.approval.write && self.engine_turn(&c.id);
                if c.accept != Accept::Auto || drafted {
                    let i2 = inst.clone();
                    let tools = blocking(move || i2.tools()).await?;
                    let read_only = tools.iter().any(|t| t["name"] == name.as_str() && t["readOnly"] == true);
                    if !read_only && drafted {
                        let what = a["summary"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
                        return self.draft(
                            c,
                            ApprovalRow {
                                kind: "tool".into(),
                                instance_id: id.clone(),
                                text: what.unwrap_or_else(|| format!("{id}: {name}")),
                                tool: Some(name.clone()),
                                input: a["input"].clone(),
                                ..Default::default()
                            },
                        );
                    }
                    if !read_only {
                        return Ok(json!(format!("Not run (observe mode): {name} changes things outside; only read-only tools run in this mode.")));
                    }
                }
                let input = a["input"].clone();
                Ok(json!(blocking(move || inst.call_tool(&name, &input)).await??))
            }
            "routine_done" => {
                let mut r = self.store.run(&s("run_id"))?;
                if r.bot_id != c.id {
                    bail!("No such routine run.");
                }
                r.state = a["result"].as_str().filter(|x| ["done", "nothing", "failed"].contains(x)).unwrap_or("done").into();
                r.summary = truncate(a["summary"].as_str().unwrap_or("").trim(), 1000);
                r.ended_at = Some(now_ms());
                self.store.save_run(&r)?;
                self.changed();
                Ok(json!("Recorded."))
            }
            "get_config" => Ok(json!({"config": self.store.bot(&c.id)?.config})),
            "request_secret" => {
                if self.engine_turn(&c.id) {
                    bail!("Only when the owner asks for it in this session directly: this turn was started by events or reports. Tell the owner instead.");
                }
                let iid = s("instance_id");
                if !bot_instances(c).contains(&iid) {
                    bail!("{iid} is not one of your connector instances (triggers, notify or allow).");
                }
                let inst = self.store.instances()?.into_iter().find(|i| i.id == iid).ok_or_else(|| anyhow!("No instance {iid}"))?;
                let m = self.manifest(&inst.connector_id).ok_or_else(|| anyhow!("Connector {} is not installed", inst.connector_id))?;
                let secret = secret_keys(&m.config);
                if secret.is_empty() {
                    bail!("This connector has no secret settings.");
                }
                let mut fields: Vec<String> = a["fields"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(str::to_string).collect();
                if fields.is_empty() {
                    fields = secret.clone();
                }
                if let Some(bad) = fields.iter().find(|f| !secret.contains(f)) {
                    bail!("{bad} is not a secret setting; secret ones: {}", secret.join(", "));
                }
                let req = SecretRequest { id: short_id("sr"), instance_id: iid.clone(), fields, reason: truncate(&s("reason"), 300) };
                {
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(c.id.clone()).or_default();
                    rt.secret_requests.retain(|r| r.instance_id != iid);
                    rt.secret_requests.push(req);
                }
                if let Ok(h) = self.hub() {
                    h.emit_event(json!({"type": "bots.secretsNeeded", "botId": c.id, "name": c.name, "pending": [{"id": iid, "name": inst.name}]}));
                }
                self.changed();
                Ok(json!("The owner now has a card in this session to enter it; the value goes straight into the connector configuration and you never see it. You get a message once it is saved. Do not ask for it in the chat."))
            }
            "update_config" => {
                // Only on the owner's word: a turn started by events or reports could carry someone else's text
                if self.engine_turn(&c.id) {
                    bail!(
                        "Only when the owner asks for it in this session directly: this turn was started by events or reports. \
                         Nothing changed; tell the owner what you would change instead."
                    );
                }
                let old = self.store.bot(&c.id)?.config;
                let changes = &a["changes"];
                if !changes.is_object() {
                    bail!("`changes` must be an object with the fields to change.");
                }
                let mut unknown = vec![];
                tools::unknown_keys(&tools::draft(), changes, "", &mut unknown);
                if !unknown.is_empty() {
                    bail!("Unknown fields: {}. Nothing changed; use only the fields get_config returns.", unknown.join(", "));
                }
                let mut v = serde_json::to_value(&old)?;
                merge_patch(&mut v, changes);
                v["id"] = json!(old.id);
                v["promptRevision"] = json!(old.prompt_revision);
                let (nc, instances, errors, warnings) = self.check_draft(&json!({"draft": v, "instances": a["instances"]})).await?;
                let Some(nc) = nc.filter(|_| errors.is_empty()) else {
                    bail!("Nothing changed; fix these and try again:\n- {}", errors.join("\n- "));
                };
                if nc == old && instances.is_empty() {
                    return Ok(json!("Nothing changed."));
                }
                let summary = truncate(&s("reason"), 300);
                let items = sensitive_changes(&old, &nc);
                if !items.is_empty() {
                    let id = short_id("change");
                    self.bots.lock().unwrap().entry(c.id.clone()).or_default().pending =
                        Some(PendingChange { id, config: nc, instances, summary: summary.clone(), items: items.clone() });
                    // The pending card shows in the Bot's session bar through bots.list
                    self.changed();
                    if let Ok(h) = self.hub() {
                        h.emit_event(json!({"type": "bots.confirm", "botId": c.id, "name": c.name, "summary": summary}));
                    }
                    return Ok(json!(format!(
                        "Waiting for the owner: changing {} needs their confirmation in the app. Nothing has changed yet; \
                         tell them in one sentence what to confirm. Their answer arrives as a message.",
                        items.join(", ")
                    )));
                }
                let (_, pending) = self.apply_config(nc, &instances, "bot").await?;
                let mut out = String::from("Saved; instruction changes apply from your next turn and the owner can restore earlier prompt revisions.");
                if !warnings.is_empty() {
                    out += &format!("\nWarnings:\n- {}", warnings.join("\n- "));
                }
                out += &secrets_note(&pending);
                Ok(json!(out))
            }
            "propose_connector" => {
                // A task built it; the Bot checked it and submits it from the task's host
                let t = self.bot_task(&c.id, &s("task_id"))?;
                let path = s("path");
                let path = if path.starts_with(['/', '~']) || path.get(1..2) == Some(":") {
                    path
                } else {
                    format!("{}/{}", t.cwd.trim_end_matches(['/', '\\']), path)
                };
                let staged = self.package_from_host(&t.host, &path).await?;
                if builtin::RESERVED.contains(&staged.manifest.id.as_str()) {
                    bail!("Connector id {} is reserved; have the task choose another", staged.manifest.id);
                }
                let v = self.stage(staged)?;
                if let (Ok(h), Some(sr)) = (self.hub(), bot.session.as_ref()) {
                    h.emit_event(json!({"type": "bots.connectorProposal", "token": v["token"], "id": v["manifest"]["id"], "name": v["manifest"]["name"], "host": sr.host, "sessionId": sr.session_id}));
                }
                let list = |k: &str| {
                    v["manifest"]["permissions"][k].as_array().map(|x| x.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")).filter(|x| !x.is_empty()).unwrap_or_else(|| "none".into())
                };
                Ok(json!(format!(
                    "Submitted {} {} for review (network: {}; commands: {}). It is installed only when the owner confirms in the app.",
                    v["manifest"]["id"].as_str().unwrap_or(""),
                    v["manifest"]["version"].as_str().unwrap_or(""),
                    list("net"),
                    list("exec"),
                )))
            }
            t if tools::SETUP_TOOLS.contains(&t) => self.setup_tool(t, &a).await,
            "notes_read" => Ok(json!(self.store.bot(&c.id)?.notes)),
            "notes_write" => {
                self.store.set_notes(&c.id, &truncate(&s("text"), 8000))?;
                Ok(json!("saved"))
            }
            "memory_list" => {
                let scope_filter = if a.get("scope").is_none() || a["scope"].is_null() {
                    None
                } else {
                    Some(resolve_memory_scope(c, &a["scope"])?)
                };
                let rows = self.store.memories(&c.id, scope_filter.as_deref())?;
                Ok(json!(rows))
            }
            "memory_save" => {
                let trust = self.turn_trust(&c.id);
                if trust == TurnTrust::External {
                    bail!("Cannot save memories during an external event or routine turn. Only the owner, approval edits, or task reports (for their own workspace) may save memories.");
                }
                let scope = resolve_memory_scope(c, &a["scope"])?;
                if trust == TurnTrust::TaskReport {
                    if scope.is_empty() {
                        bail!("Global memories (scope \"\") can only be saved in an owner turn or after an owner draft edit, not from a task report.");
                    }
                    let allowed_ws = self.bots.lock().unwrap().get(&c.id).is_some_and(|r| r.turn_workspaces.contains(&scope));
                    if !allowed_ws {
                        bail!("Task reports may only save memories for the workspace of the reporting task (got \"{scope}\").");
                    }
                }
                let saved = self.store.save_memory(
                    &c.id,
                    a["id"].as_str(),
                    &scope,
                    &s("content"),
                    trust.memory_source(),
                    now_ms(),
                )?;
                // Intentionally do NOT call session.setSystemPrompt here: keeps Bot KV cache intact and avoids restarting the CLI tool
                Ok(json!(saved))
            }
            "memory_delete" => {
                let trust = self.turn_trust(&c.id);
                if trust == TurnTrust::External {
                    bail!("Cannot delete memories during an external event or routine turn.");
                }
                let mid = s("id");
                let existing = self.store.memory(&mid)?;
                if existing.bot_id != c.id {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "bots.memoryNotFound",
                        format!("Memory not found: {mid}"),
                    )
                    .param("id", mid.as_str())
                    .into());
                }
                if trust == TurnTrust::TaskReport {
                    let allowed_ws = !existing.scope.is_empty()
                        && self.bots.lock().unwrap().get(&c.id).is_some_and(|r| r.turn_workspaces.contains(&existing.scope));
                    if !allowed_ws || existing.source == "owner" {
                        bail!("Task report turns cannot delete global or owner-authored memories.");
                    }
                }
                self.store.delete_memory(&c.id, &mid)?;
                Ok(json!("deleted"))
            }
            "bot_guide" => {
                let manifests = self.manifests();
                let instances = self.store.instances().unwrap_or_default();
                let topic = s("topic");
                if !topic.trim().is_empty() {
                    crate::guides::render_bot_guide(&topic, c, &manifests, &instances)
                } else {
                    let topics: Vec<String> = crate::guides::bot_guide_topics(c, &manifests, &instances)
                        .into_iter()
                        .map(|e| e.topic)
                        .collect();
                    crate::tools::render_bot_action_guide(a["action"].as_str(), a["group"].as_str(), &topics)
                }
            }
            "sop_get" => crate::guides::render_sop_get(&c.sops, a["id"].as_str(), a["reference"].as_str()),
            _ => bail!("Unknown tool: {tool}"),
        }
    }

    pub(super) async fn read_thread(&self, bot_id: &str, event_id: &str, cursor: Option<&str>) -> Result<Value> {
        let e = self.bot_event(bot_id, event_id)?;
        let inst = self.instance(&e.instance_id).ok_or_else(|| anyhow!("This event's source is not running."))?;
        let cursor = cursor.map(str::to_string);
        let page = blocking(move || inst.read_context(&e.thread, cursor.as_deref())).await??;
        Ok(serde_json::to_value(page)?)
    }

    pub(super) fn instance_plugin(&self, id: &str) -> Option<String> {
        if id == APP_INSTANCE {
            return Some(builtin::APP_NOTIFY.into());
        }
        self.store.instances().ok()?.into_iter().find(|i| i.id == id).map(|i| i.connector_id)
    }

    /// Instances a Bot may use tools of: the ones it picked, whose connector has the tools capability
    fn tool_instances(&self, c: &BotConfig) -> Vec<String> {
        c.triggers
            .iter()
            .chain(c.notify.iter())
            .filter(|id| self.instance_plugin(id).and_then(|p| self.manifest(&p)).is_some_and(|m| m.has("tools")))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }

    pub(super) fn bot_task(&self, bot_id: &str, id: &str) -> Result<TaskRow> {
        let t = self.store.task(id)?;
        if t.bot_id != bot_id {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "bots.taskNotFound",
                format!("Task not found: {id}"),
            )
            .param("id", id)
            .into());
        }
        Ok(t)
    }

    pub async fn task_tool(&self, task_id: &str, tool: &str, a: Value) -> Result<Value> {
        let (tool_owned, a) = crate::tools::unwrap_task_call(tool, a)?;
        let tool = tool_owned.as_str();
        let t = self.store.task(task_id)?;
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        match tool {
            "report" => {
                let state = s("state");
                if !["progress", "ready", "blocked", "failed", "dropped"].contains(&state.as_str()) {
                    bail!("state must be progress, ready, blocked, failed or dropped");
                }
                if t.hold {
                    return Ok(json!("This task was stopped by the owner; nothing more is needed."));
                }
                let options: Vec<String> = a["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .take(6)
                    .map(|x| truncate(x, 120))
                    .collect();
                let details = a["details"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(|x| truncate(x, 4000));
                let learned = a["learned"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(|x| truncate(x, 300));
                let mut report = json!({
                    "state": state,
                    "summary": s("summary"),
                    "question": a["question"],
                    "links": a["links"],
                    "at": now_ms(),
                });
                if !options.is_empty() {
                    report["options"] = json!(options);
                }
                if let Some(d) = &details {
                    report["details"] = json!(d);
                }
                if let Some(l) = &learned {
                    report["learned"] = json!(l);
                }
                let bot_cfg = self.store.bot(&t.bot_id).ok().map(|b| b.config);
                let Some((t, sop_id, entering_review, hit_review_cap)) = self.store.update_task(task_id, |fresh| {
                    if fresh.hold {
                        return Ok(None);
                    }
                    fresh.last_report = Some(report);
                    let sop_id = fresh.spec["sop"].as_str().map(str::to_string);
                    let sop_has_delivery = sop_id
                        .as_deref()
                        .and_then(|id| bot_cfg.as_ref()?.sop_by_id(id))
                        .is_some_and(|sop| sop.enabled && !sop.delivery.trim().is_empty());
                    let review_count = fresh.spec["reviewCount"].as_u64().unwrap_or(0) as u32;
                    let entering_review = state == "ready" && sop_has_delivery && review_count < MAX_SOP_REVIEWS;
                    let hit_review_cap = state == "ready" && sop_has_delivery && review_count >= MAX_SOP_REVIEWS;
                    match state.as_str() {
                        "ready" => fresh.state = if entering_review { TaskState::Reviewing } else { TaskState::Ready },
                        "blocked" => fresh.state = TaskState::NeedsYou,
                        "failed" => fresh.state = TaskState::Failed,
                        "dropped" => fresh.state = TaskState::Done,
                        _ => {}
                    }
                    if matches!(state.as_str(), "failed" | "dropped") {
                        fresh.ended_at = Some(now_ms());
                    }
                    Ok(Some((fresh.clone(), sop_id, entering_review, hit_review_cap)))
                })? else {
                    return Ok(json!("This task was stopped by the owner; nothing more is needed."));
                };
                if state == "blocked" {
                    let q = a["question"].as_str().filter(|q| !q.is_empty()).map(str::to_string).unwrap_or(s("summary"));
                    self.attention(&t.bot_id, Some(&t.id), &format!("{}: {q}", t.title), "normal");
                } else if state == "failed" {
                    self.attention(&t.bot_id, Some(&t.id), &format!("{}: {}", t.title, s("summary")), "normal");
                } else if hit_review_cap {
                    self.attention(
                        &t.bot_id,
                        Some(&t.id),
                        &format!("{} (auto pre-review limit reached, ready for your review): {}", t.title, truncate(&s("summary"), 200)),
                        "normal",
                    );
                }
                let links = a["links"].as_array().map(|l| l.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
                let card_state = if entering_review { "reviewing" } else { state.as_str() };
                let sop_attr = sop_id.as_deref().map(|id| format!(" sop=\"{}\"", attr(id))).unwrap_or_default();
                let mut card = format!("<report task=\"{}\" title=\"{}\"{sop_attr} state=\"{card_state}\">\n{}", t.id, attr(&t.title), clip(&s("summary")));
                if let Some(q) = a["question"].as_str().filter(|q| !q.is_empty()) {
                    card.push_str(&format!("\nQuestion: {q}"));
                }
                if !options.is_empty() {
                    card.push_str(&format!("\nOptions: {}", options.join(" | ")));
                }
                if !links.is_empty() {
                    card.push_str(&format!("\nLinks: {links}"));
                }
                if let Some(l) = &learned {
                    card.push_str(&format!("\nLearned: {l}"));
                }
                if hit_review_cap {
                    card.push_str(&format!("\nNote: already returned for SOP fixes {MAX_SOP_REVIEWS} times; escalated directly to ready for the owner."));
                }
                card.push_str("\n</report>");
                let ws_key = BotConfig::workspace_key(&t.host, &t.workspace);
                let workspaces = if ws_key.is_empty() { vec![] } else { vec![ws_key] };
                let reviewing = if entering_review { vec![t.id.clone()] } else { vec![] };
                self.push_item(&t.bot_id, Inbox {
                    text: card,
                    events: vec![],
                    wake: state != "progress",
                    owner: false,
                    trust: TurnTrust::TaskReport,
                    workspaces,
                    reviewing,
                    run: None,
                    db_id: None,
                });
                if !t.active() {
                    self.release_task_desktop(&t).await;
                    self.start_queued_for_host(&t.bot_id, &t.host).await;
                }
                Ok(json!(if entering_review { "Reported to the Bot for SOP pre-review." } else { "Reported to the Bot." }))
            }
            "ack" => {
                let text = s("text");
                let mut already_sent: Option<String> = None;
                let updated = self.store.update_task(task_id, |fresh| {
                    if let Some(sent) = fresh.spec["ack"].as_str().filter(|a| !a.is_empty()) {
                        already_sent = Some(sent.to_string());
                        return Ok(None);
                    }
                    fresh.spec["ack"] = json!(text);
                    Ok(Some(fresh.clone()))
                })?;
                if let Some(sent) = already_sent {
                    return Ok(json!(format!("Already acknowledged when the task was created (\"{sent}\"); nothing sent.")));
                }
                let t = updated.ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "bots.taskNotFound",
                        format!("Task not found: {task_id}"),
                    )
                    .param("id", task_id)
                })?;
                let bot = self.store.bot(&t.bot_id)?;
                // The acknowledgement goes back to the source conversation, when there is one that takes replies
                let event_id = a["event_id"].as_str().map(str::to_string).or(t.event_ids.first().cloned());
                if let (Accept::Auto, Some(eid)) = (bot.config.accept, event_id) {
                    if let Some(o) = self.store.event(&eid).ok().and_then(|e| self.ack_row(&t, &e, &text)) {
                        self.send_out(o).await;
                    }
                }
                Ok(json!("ok"))
            }
            "handback" => {
                let reason = s("reason");
                if let Some(eid) = a["event_id"].as_str() {
                    if let Ok(mut e) = self.store.event(eid) {
                        e.disposition = EventDisposition::Queued;
                        e.task_id = None;
                        let _ = self.store.update_event(&e);
                    }
                }
                self.push(
                    &t.bot_id,
                    format!("<handback task=\"{}\" event=\"{}\">{reason}</handback>", t.id, a["event_id"].as_str().unwrap_or("")),
                    true,
                );
                Ok(json!("Handed back to the Bot."))
            }
            "read_event" => {
                let id = s("event_id");
                let e = self.store.event(&id)?;
                if e.bot_id != t.bot_id {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "bots.eventNotFound",
                        format!("Event not found: {id}"),
                    )
                    .param("id", id)
                    .into());
                }
                Ok(serde_json::to_value(e)?)
            }
            "read_thread" => self.read_thread(&t.bot_id, &s("event_id"), a["cursor"].as_str()).await,
            "connector_kit" => {
                let dir = kit_dir(&t.cwd, a["dir"].as_str());
                let mut written = vec![];
                for (rel, content) in tools::connector_kit() {
                    let path = format!("{dir}/{rel}");
                    if let Some((parent, _)) = path.rsplit_once('/') {
                        // "already exists" is fine
                        let _ = self.rpc(&t.host, "fs.mkdir", json!({"path": parent})).await;
                    }
                    self.rpc(&t.host, "fs.write", json!({"path": path, "content": content})).await?;
                    written.push(rel);
                }
                Ok(json!(format!(
                    "Wrote {dir}: {}. Read GUIDE.md first. Add the connector as a new workspace member next to example/, build it with \
                     `cargo build --release --target wasm32-wasip2 -p <crate>` (check `cargo --version` and `rustup target list \
                     --installed` first; if Rust or the wasm32-wasip2 target is missing, report blocked with the install commands \
                     and install them only after the person's yes), copy target/wasm32-wasip2/release/<crate_name>.wasm into a \
                     folder with its connector.json (named as `main`) and prompt.md, then report ready with that folder's path \
                     relative to your directory: the Bot checks it and submits it to the owner. Do not install it yourself.",
                    written.join(", ")
                )))
            }
            "sop_get" => {
                let bound_id = t.spec["sop"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| anyhow!("This task is not bound to any SOP."))?;
                let bot = self.store.bot(&t.bot_id)?;
                let bound_sop = bot
                    .config
                    .sop_by_id(bound_id)
                    .filter(|s| s.enabled)
                    .ok_or_else(|| anyhow!("Bound SOP `{bound_id}` is disabled or no longer configured."))?;
                if let Some(req_id) = a["id"].as_str().map(str::trim).filter(|v| !v.is_empty()) {
                    if req_id != bound_sop.id && !bound_sop.name.eq_ignore_ascii_case(req_id) {
                        bail!("Task may only read its bound SOP (`{bound_id}`).");
                    }
                }
                let ref_arg = a["reference"].as_str().map(str::trim).filter(|v| !v.is_empty());
                let res = crate::guides::render_sop_get(std::slice::from_ref(bound_sop), Some(bound_id), ref_arg)?;
                if ref_arg.is_none() {
                    if let (Some(fetched), Some(ver)) = (res["id"].as_str(), res["version"].as_u64()) {
                        if fetched == bound_id {
                            let expected_sid = t.session_id.clone();
                            let _ = self.store.update_task(task_id, |fresh| {
                                if fresh.session_id != expected_sid || fresh.spec["sop"].as_str() != Some(bound_id) {
                                    return Ok(None);
                                }
                                let seen = fresh.spec["sopVersion"].as_u64().unwrap_or(0).max(ver);
                                let notified = fresh.spec["sopNotifiedVersion"].as_u64().unwrap_or(0).max(ver);
                                fresh.spec["sopVersion"] = json!(seen);
                                fresh.spec["sopNotifiedVersion"] = json!(notified);
                                Ok(Some(()))
                            });
                        }
                    }
                }
                Ok(res)
            }
            "task_guide" => {
                let topic = s("topic");
                if !topic.trim().is_empty() {
                    crate::guides::render_task_guide(&topic)
                } else {
                    crate::tools::render_task_action_guide(a["action"].as_str())
                }
            }
            _ => bail!("Unknown tool: {tool}"),
        }
    }
}
