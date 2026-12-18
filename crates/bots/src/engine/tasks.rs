use super::helpers::{
    brief, is_desktop_unavailable, is_not_git_repo, now_ms, phase1_handoff_text, task_uses_browser, task_uses_computer,
    truncate,
};
use super::{Engine, ENGINE_ORIGIN};
use crate::config::BotConfig;
use crate::prompt;
use crate::store::{EventRow, TaskRow, TaskState};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use yi_proto::{error_codes, AppError};

fn worktree_add_payload(t: &TaskRow) -> Value {
    let mut payload = json!({
        "cwd": t.workspace,
        "name": t.id.replace('_', "-"),
        "autoName": true,
    });
    if let Some(slug) = t.spec["branchSlug"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        payload["branchSlug"] = json!(slug);
    }
    payload
}

struct StartingTaskGuard<'a> {
    engine: &'a Engine,
    task_id: String,
}

impl Drop for StartingTaskGuard<'_> {
    fn drop(&mut self) {
        self.engine.starting_tasks.lock().unwrap().remove(&self.task_id);
    }
}

impl Engine {
    pub(super) async fn mark_task_done_inner(
        &self,
        tid: &str,
        bot_filter: Option<&str>,
        journal_note: &str,
        settle_ready: bool,
        resolved_by: &str,
    ) -> Result<()> {
        let t = self.store.task(tid)?;
        if let Some(bf) = bot_filter {
            if t.bot_id != bf {
                bail!("Task not found: {tid}");
            }
        }
        if t.state != TaskState::Done {
            if let Some(sid) = t.session_id.as_deref() {
                let _ = self.rpc("session.interrupt", json!({ "sessionId": sid })).await;
            }
        }
        // Check & transition atomically inside the SQLite transaction so concurrent `tasks.markDone`
        // and `interactions.resolve` clicks never duplicate completion journals or side effects.
        let transitioned = self
            .store
            .update_task(tid, |fresh| {
                if fresh.state == TaskState::Done {
                    return Ok(None);
                }
                fresh.state = TaskState::Done;
                fresh.ended_at = Some(now_ms());
                Ok(Some(fresh.clone()))
            })?
            .is_some();
        self.store.resolve_attention(None, Some(tid), now_ms())?;
        let status_line = format!("Marked done by {resolved_by}");
        if settle_ready {
            Box::pin(self.settle_task_interactions(
                tid,
                &["task_ready"],
                "allow_once",
                resolved_by,
                &status_line,
                Some(journal_note),
            ))
            .await;
        }
        Box::pin(self.settle_task_interactions(
            tid,
            &["task_decision"],
            "superseded",
            resolved_by,
            &status_line,
            Some(journal_note),
        ))
        .await;
        if transitioned {
            self.journal_task_completion(&t.bot_id, tid, "done", &t.title, journal_note);
            self.release_task_desktop(&t).await;
            Box::pin(self.start_queued(&t.bot_id)).await;
        }
        self.changed();
        Ok(())
    }

    #[allow(dead_code)]
    pub(super) async fn reopen(&self, t: &mut TaskRow) -> Result<()> {
        self.reopen_inner(t, true).await
    }

    pub(super) async fn reopen_inner(&self, t: &mut TaskRow, settle_decisions: bool) -> Result<()> {
        if !t.state.can_reopen() || t.session_id.is_none() {
            return Ok(());
        }
        let updated = self.store.update_task(&t.id, |fresh| {
            if !fresh.state.can_reopen() || fresh.session_id.is_none() {
                return Ok(None);
            }
            fresh.state = TaskState::Working;
            fresh.started_at = Some(now_ms());
            if fresh.last_report.as_ref().is_some_and(|r| r["state"] == "blocked") {
                fresh.last_report = None;
            }
            Ok(Some(fresh.clone()))
        })?;
        if let Some(fresh) = updated {
            *t = fresh;
            self.store.resolve_attention(None, Some(&t.id), now_ms())?;
            let kinds: &[&str] = if settle_decisions {
                super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS
            } else {
                &["task_ready"]
            };
            self.settle_task_interactions(
                &t.id,
                kinds,
                "superseded",
                "system",
                "Task reopened",
                Some("Task reopened"),
            )
            .await;
            self.changed();
        }
        Ok(())
    }

    pub(super) async fn promote_reviewing_to_ready(&self, task_id: &str, notify: bool, review_note: Option<&str>) -> Result<()> {
        let Some(t) = self.store.update_task(task_id, |t| {
            if t.state != TaskState::Reviewing {
                return Ok(None);
            }
            t.state = TaskState::Ready;
            if let Some(note) = review_note {
                if let Some(r) = t.last_report.as_mut().and_then(Value::as_object_mut) {
                    r.insert("reviewNote".into(), json!(truncate(note, 500)));
                }
            }
            Ok(Some(t.clone()))
        })? else {
            return Ok(());
        };
        let summary_j = review_note
            .map(str::to_string)
            .or_else(|| t.last_report.as_ref().and_then(|r| r["summary"].as_str()).map(str::to_string))
            .unwrap_or_default();
        let details = t
            .last_report
            .as_ref()
            .and_then(|r| r["details"].as_str())
            .map(str::to_string);
        if notify {
            if let Ok(bot) = self.store.bot(&t.bot_id) {
                let _ = self
                    .create_task_ready_interaction(&bot.config, &t, &summary_j, details.as_deref(), true)
                    .await;
            }
        } else {
            self.settle_task_interactions(
                &t.id,
                super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                "superseded",
                "system",
                "Promoted to ready silently",
                Some("Promoted to ready silently"),
            )
            .await;
            let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
        }
        self.journal_task_completion(&t.bot_id, &t.id, "ready", &t.title, &summary_j);
        self.release_task_desktop(&t).await;
        self.start_queued(&t.bot_id).await;
        self.changed();
        Ok(())
    }

    pub(super) fn desktop_holder(&self, except_task: Option<&str>) -> Result<Option<TaskRow>> {
        Ok(self
            .store
            .active_tasks()?
            .into_iter()
            .find(|x| except_task != Some(x.id.as_str()) && x.state != TaskState::Queued && task_uses_computer(x)))
    }

    pub(super) async fn check_task_desktop_ready(&self, t: &TaskRow) -> Result<()> {
        if !task_uses_computer(t) {
            return Ok(());
        }
        let starting_cu_id = self
            .starting_tasks
            .lock()
            .unwrap()
            .iter()
            .find(|(id, (_, cu))| id.as_str() != t.id.as_str() && *cu)
            .map(|(id, _)| id.clone());
        if let Some(other_id) = starting_cu_id {
            let other_title = self
                .store
                .task(&other_id)
                .map(|x| x.title)
                .unwrap_or_else(|_| other_id);
            return Err(AppError::coded(
                error_codes::BUSY,
                "bots.desktopTaskBusy",
                format!("Another desktop task \"{other_title}\" is currently starting"),
            )
            .param("title", other_title.as_str())
            .into());
        }
        if let Some(other) = self.desktop_holder(Some(&t.id))? {
            return Err(AppError::coded(
                error_codes::BUSY,
                "bots.desktopTaskBusy",
                format!("Another desktop task \"{}\" is already running", other.title),
            )
            .param("title", other.title.as_str())
            .into());
        }
        let Some(sid) = t.session_id.as_deref() else { return Ok(()) };
        let cu = self.rpc("computerUse.status", json!({ "sessionId": sid })).await?;
        if cu["supported"] == false {
            bail!("Computer use is not supported on this machine");
        }
        if cu["status"] == "desktopUnavailable" {
            bail!("Desktop unavailable; unlock the computer first");
        }
        if cu["enabled"] != true {
            let _ = self
                .rpc("session.computerUse", json!({"sessionId": sid, "action": "enable"}))
                .await?;
        }
        Ok(())
    }

    pub(super) async fn release_task_desktop(&self, t: &TaskRow) {
        if task_uses_computer(t) {
            if let Some(sid) = t.session_id.as_deref() {
                let _ = self
                    .rpc("session.computerUse", json!({"sessionId": sid, "action": "stop"}))
                    .await;
            }
        }
    }

    pub(super) async fn try_start(&self, task_id: &str) -> Result<TaskState> {
        // Atomically reserve a concurrency & desktop slot BEFORE dropping the lock so concurrent
        // `try_start` calls cannot exceed `maxConcurrent` or start two `computerUse` tasks.
        let (bot_cfg, task_row) = {
            let mut starting = self.starting_tasks.lock().unwrap();
            if starting.contains_key(task_id) {
                return Ok(self.store.task(task_id)?.state);
            }
            let t = self.store.task(task_id)?;
            if t.state != TaskState::Queued || t.hold {
                return Ok(t.state);
            }
            let bot = self.store.bot(&t.bot_id)?;
            let active_db = self
                .store
                .active_tasks()?
                .into_iter()
                .filter(|x| x.bot_id == t.bot_id && x.state.is_in_flight() && !starting.contains_key(&x.id))
                .count();
            let starting_for_bot = starting
                .values()
                .filter(|(bid, _)| bid == &t.bot_id)
                .count();
            if active_db + starting_for_bot >= bot.config.task.max_concurrent as usize {
                return Ok(TaskState::Queued);
            }
            let uses_cu = task_uses_computer(&t);
            if uses_cu {
                let starting_uses_cu = starting.values().any(|(_, cu)| *cu);
                if starting_uses_cu || self.desktop_holder(Some(&t.id))?.is_some() {
                    return Ok(TaskState::Queued);
                }
            }
            starting.insert(task_id.to_string(), (t.bot_id.clone(), uses_cu));
            (bot.config, t)
        };
        let _start_guard = StartingTaskGuard {
            engine: self,
            task_id: task_id.to_string(),
        };

        let r = self.start_task(&bot_cfg, task_row).await;
        if let Err(ref e) = r {
            let err_summary = truncate(&format!("Failed to start task: {e:#}"), 400);
            let _ = self.store.update_task(task_id, |fresh| {
                if fresh.state == TaskState::Queued {
                    fresh.state = TaskState::Failed;
                    fresh.ended_at = Some(now_ms());
                    fresh.last_report = Some(json!({
                        "state": "failed",
                        "summary": err_summary,
                        "at": now_ms(),
                    }));
                    Ok(Some(()))
                } else {
                    Ok(None)
                }
            });
            self.changed();
        }
        // Keep `_start_guard` held until `Queued -> Failed` has been persisted so concurrent callers cannot race.
        drop(_start_guard);
        r
    }

    pub(super) async fn start_queued(&self, bot_id: &str) {
        for t in self.store.active_tasks().unwrap_or_default() {
            if t.state == TaskState::Queued && !t.hold && (bot_id.is_empty() || t.bot_id == bot_id) {
                let _ = self.try_start(&t.id).await;
            }
        }
    }

    async fn rollback_worktree(&self, worktree: &Option<Value>) {
        if let Some(path) = worktree.as_ref().and_then(|w| w["path"].as_str()) {
            let _ = self
                .rpc("git.worktreeRemove", json!({"path": path, "force": true}))
                .await;
        }
    }

    async fn start_task(&self, c: &BotConfig, mut t: TaskRow) -> Result<TaskState> {
        let orig_cwd = t.cwd.clone();
        let orig_mode = t.mode().to_string();
        let mut mode = orig_mode.clone();
        let mut worktree: Option<Value> = None;
        let cwd = match mode.as_str() {
            "worktree" => match self.rpc("git.worktreeAdd", worktree_add_payload(&t)).await {
                Ok(mut w) => {
                    if let Some(obj) = w.as_object_mut() {
                        obj.insert("botCreated".into(), json!(true));
                    }
                    let path = w["path"].as_str().unwrap_or(&t.workspace).to_string();
                    worktree = Some(w);
                    path
                }
                Err(e) if is_not_git_repo(&e) => {
                    mode = "repo".into();
                    t.spec["mode"] = json!("repo");
                    t.workspace.clone()
                }
                Err(e) => return Err(e),
            },
            "repo" => t.workspace.clone(),
            _ => {
                let _ = self.rpc("fs.mkdir", json!({ "path": t.cwd })).await;
                t.cwd.clone()
            }
        };

        let sop = t.spec["sop"].as_str().and_then(|id| c.sop_by_id(id)).filter(|s| s.enabled);
        let memories = self.store.memories_for_task(&c.id, "local", &t.workspace).unwrap_or_default();
        let branch = worktree.as_ref().and_then(|w| w["branch"].as_str());
        let env = prompt::TaskEnv {
            mode: &mode,
            cwd: &cwd,
            workspace: &t.workspace,
            branch,
            sop,
            memories: &memories,
        };
        let task_prompt = prompt::task_prompt_for(c, Some(&env));
        let events: Vec<EventRow> = t.event_ids.iter().filter_map(|id| self.store.event(id).ok()).collect();
        t.cwd = cwd.clone();
        t.worktree = worktree.clone();
        let initial_brief = brief(&t, &events, &|id| self.connector_label(id));

        let want_cu = task_uses_computer(&t);
        let want_browser = task_uses_browser(&t);
        let account_id = t.spec["accountId"].as_str().or(c.task.account_id.as_deref());
        let task_agent = super::session_agent_id(&t.spec)
            .unwrap_or_else(|| c.task.tool.trim().to_string());
        let allowed = self.backend.mcp_supported_agents();
        if !crate::config::is_valid_bot_agent_for(&task_agent, Some(&allowed)) {
            self.rollback_worktree(&worktree).await;
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.taskToolUnsupported",
                format!("Tasks can only use AI agents that support MCP: {task_agent}"),
            )
            .param("tool", task_agent.as_str())
            .param("agent", task_agent.as_str())
            .into());
        }
        let mut create_params = json!({
            "cwd": cwd,
            "title": t.title,
            "model": t.spec["model"],
            "effort": t.spec["effort"],
            "permissionMode": c.task.permission_mode,
            "accountId": account_id,
            "appendSystemPrompt": task_prompt,
            "bot": self.link(c, "task", Some(&t.id)),
            "computerUse": want_cu,
            "browserUse": want_browser,
        });
        super::apply_session_create_agent(&mut create_params, &task_agent);

        let info = match self.rpc("session.create", create_params).await {
            Ok(info) => info,
            Err(e) if want_cu && is_desktop_unavailable(&e) => {
                // Park task until owner unlocks desktop
                let mut fb_params = json!({
                    "cwd": cwd,
                    "title": t.title,
                    "model": t.spec["model"],
                    "effort": t.spec["effort"],
                    "permissionMode": c.task.permission_mode,
                    "accountId": account_id,
                    "appendSystemPrompt": task_prompt,
                    "bot": self.link(c, "task", Some(&t.id)),
                    "computerUse": false,
                    "browserUse": want_browser,
                });
                super::apply_session_create_agent(&mut fb_params, &task_agent);
                let fallback = match self.rpc("session.create", fb_params).await {
                    Ok(fb) => fb,
                    Err(fb_err) => {
                        self.rollback_worktree(&worktree).await;
                        return Err(fb_err);
                    }
                };
                let Some(sid) = fallback["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    self.rollback_worktree(&worktree).await;
                    bail!("session.create returned no session id");
                };
                let sid_for_db = sid.clone();
                let mode_for_fb = mode.clone();
                let claimed = self.store.update_task(&t.id, |fresh| {
                    if fresh.state != TaskState::Queued || fresh.hold {
                        return Ok(None);
                    }
                    fresh.session_id = Some(sid_for_db.clone());
                    fresh.cwd = cwd.clone();
                    fresh.worktree = worktree.clone();
                    fresh.spec["mode"] = json!(mode_for_fb);
                    fresh.state = TaskState::NeedsYou;
                    fresh.spec["pendingBrief"] = json!(true);
                    fresh.last_report = Some(json!({
                        "state": "blocked",
                        "summary": "Desktop is locked or unavailable. Unlock and click Continue.",
                        "at": now_ms(),
                    }));
                    Ok(Some(()))
                })?;
                if claimed.is_none() {
                    let _ = self.rpc("session.delete", json!({ "sessionId": sid })).await;
                    self.rollback_worktree(&worktree).await;
                    return Ok(self.store.task(&t.id)?.state);
                }
                self.attention(&c.id, Some(&t.id), &format!("{}: desktop unavailable, unlock to continue", t.title), "normal");
                self.changed();
                return Ok(TaskState::NeedsYou);
            }
            Err(e) => {
                self.rollback_worktree(&worktree).await;
                return Err(e);
            }
        };

        let Some(sid) = info["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            self.rollback_worktree(&worktree).await;
            bail!("session.create returned no session id");
        };
        let final_cwd = info["cwd"].as_str().map(str::to_string).unwrap_or(cwd);

        // Persist `session_id` & `Working` atomically BEFORE `session.send` so synchronous
        // `session.updated` events and initial `yi_task` MCP calls see the bound session.
        let sid_for_db = sid.clone();
        let cwd_for_db = final_cwd.clone();
        let wt_for_db = worktree.clone();
        let mode_for_db = mode.clone();
        let claimed = self.store.update_task(&t.id, move |fresh| {
            if fresh.state != TaskState::Queued || fresh.hold {
                return Ok(None);
            }
            fresh.session_id = Some(sid_for_db);
            fresh.cwd = cwd_for_db;
            fresh.worktree = wt_for_db;
            fresh.spec["mode"] = json!(mode_for_db);
            fresh.state = TaskState::Working;
            fresh.started_at = Some(now_ms());
            Ok(Some(()))
        })?;
        if claimed.is_none() {
            let _ = self.rpc("session.delete", json!({ "sessionId": sid })).await;
            self.rollback_worktree(&worktree).await;
            return Ok(self.store.task(&t.id)?.state);
        }

        if let Err(e) = self
            .rpc(
                "session.send",
                json!({"sessionId": sid, "text": initial_brief, "queue": true, "origin": ENGINE_ORIGIN}),
            )
            .await
        {
            // Roll back SQLite FIRST so `session.delete`'s synchronous/concurrent `session.removed`
            // event cannot race and mark the task `Stopped` before this CAS clears `session_id`.
            // Only delete the session & worktree when this CAS actually won ownership of the rollback,
            // so concurrent `bots.releaseSession` / `bots.delete(sessions=false)` / `tasks.stop` are never clobbered.
            let rolled_back = self.store.update_task(&t.id, |fresh| {
                if fresh.session_id.as_deref() == Some(&sid) && fresh.state == TaskState::Working {
                    fresh.session_id = None;
                    fresh.cwd = orig_cwd.clone();
                    fresh.worktree = None;
                    fresh.spec["mode"] = json!(orig_mode);
                    fresh.state = TaskState::Queued;
                    fresh.started_at = None;
                    return Ok(Some(()));
                }
                Ok(None)
            });
            if matches!(rolled_back, Ok(Some(()))) {
                let _ = self.rpc("session.delete", json!({ "sessionId": sid })).await;
                self.rollback_worktree(&worktree).await;
            }
            return Err(e);
        }

        self.changed();
        Ok(TaskState::Working)
    }

    pub(super) async fn send_to_task(&self, t: &mut TaskRow, text: String) -> Result<()> {
        self.send_to_task_inner(t, text, true).await
    }

    pub(super) async fn send_to_task_inner(
        &self,
        t: &mut TaskRow,
        text: String,
        settle_decisions: bool,
    ) -> Result<()> {
        let Some(sid) = t.session_id.clone() else {
            bail!("Task has no session");
        };
        self.check_task_desktop_ready(t).await?;
        let pending_brief = t.spec["pendingBrief"].as_bool().unwrap_or(false);
        let payload = if pending_brief {
            let events: Vec<EventRow> = t.event_ids.iter().filter_map(|id| self.store.event(id).ok()).collect();
            let b = brief(t, &events, &|id| self.connector_label(id));
            if text.trim().is_empty() {
                b
            } else {
                format!("{b}\n\n{text}")
            }
        } else {
            text
        };
        self.rpc(
            "session.send",
            json!({"sessionId": sid, "text": payload, "queue": true, "origin": ENGINE_ORIGIN}),
        )
        .await?;
        if pending_brief {
            let _ = self.store.update_task(&t.id, |fresh| {
                fresh.spec["pendingBrief"] = json!(false);
                Ok(Some(()))
            });
            t.spec["pendingBrief"] = json!(false);
        }
        self.reopen_inner(t, settle_decisions).await?;
        Ok(())
    }

    pub(super) async fn upgrade_task_to_worktree(&self, c: &BotConfig, t: &mut TaskRow, text: &str) -> Result<Value> {
        if t.mode() != "repo" {
            bail!("Only a read-only `repo` task can be upgraded to worktree mode (current: {}).", t.mode());
        }
        if t.workspace.is_empty() {
            bail!("This task has no repository workspace to create a worktree from.");
        }
        let old_sid = t.session_id.clone().ok_or_else(|| anyhow::anyhow!("Task session not found"))?;
        let old_cwd = t.cwd.clone();
        let w = self.rpc("git.worktreeAdd", worktree_add_payload(t)).await?;
        let wt_path = w["path"].as_str().ok_or_else(|| anyhow::anyhow!("Worktree path missing"))?.to_string();
        let branch = w["branch"].as_str().map(str::to_string);

        let sop = t.spec["sop"].as_str().and_then(|id| c.sop_by_id(id)).filter(|s| s.enabled);
        let memories = self.store.memories_for_task(&c.id, "local", &t.workspace).unwrap_or_default();
        let env = prompt::TaskEnv {
            mode: "worktree",
            cwd: &wt_path,
            workspace: &t.workspace,
            branch: branch.as_deref(),
            sop,
            memories: &memories,
        };
        let task_prompt = prompt::task_prompt_for(c, Some(&env));
        let task_agent = super::session_agent_id(&t.spec)
            .unwrap_or_else(|| c.task.tool.trim().to_string());
        let allowed = self.backend.mcp_supported_agents();
        if !crate::config::is_valid_bot_agent_for(&task_agent, Some(&allowed)) {
            let _ = self.rpc("git.worktreeRemove", json!({"path": wt_path, "force": true})).await;
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.taskToolUnsupported",
                format!("Tasks can only use AI agents that support MCP: {task_agent}"),
            )
            .param("tool", task_agent.as_str())
            .param("agent", task_agent.as_str())
            .into());
        }
        let mut wt_params = json!({
            "cwd": wt_path,
            "title": t.title,
            "model": t.spec["model"],
            "effort": t.spec["effort"],
            "permissionMode": c.task.permission_mode,
            "accountId": t.spec["accountId"].as_str().or(c.task.account_id.as_deref()),
            "appendSystemPrompt": task_prompt,
            "bot": self.link(c, "task", Some(&t.id)),
            "computerUse": task_uses_computer(t),
            "browserUse": task_uses_browser(t),
            "handoffFrom": old_sid,
        });
        super::apply_session_create_agent(&mut wt_params, &task_agent);
        let info = match self.rpc("session.create", wt_params).await {
            Ok(i) => i,
            Err(e) => {
                let _ = self.rpc("git.worktreeRemove", json!({"path": wt_path, "force": true})).await;
                return Err(e);
            }
        };
        let Some(new_sid) = info["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            let _ = self.rpc("git.worktreeRemove", json!({"path": wt_path, "force": true})).await;
            bail!("Missing session id");
        };
        let final_cwd = info["cwd"].as_str().map(str::to_string).unwrap_or(wt_path.clone());
        let prior_summary = t.last_report.as_ref().and_then(|r| r["summary"].as_str()).unwrap_or("").to_string();
        let prior_context = phase1_handoff_text(t);
        let events: Vec<EventRow> = t.event_ids.iter().filter_map(|id| self.store.event(id).ok()).collect();
        let mut w_marked = w.clone();
        if let Some(obj) = w_marked.as_object_mut() {
            obj.insert("botCreated".into(), json!(true));
        }
        let mut next_t = t.clone();
        next_t.cwd = final_cwd.clone();
        next_t.worktree = Some(w_marked.clone());
        next_t.spec["mode"] = json!("worktree");
        let base_brief = brief(&next_t, &events, &|id| self.connector_label(id));
        let handoff_msg = format!(
            "{base_brief}\n\n<previous-phase mode=\"repo\" session=\"{old_sid}\">\n{prior_context}\n</previous-phase>\n\n<bot-message>\n{text}\n</bot-message>"
        );

        // Atomically bind `new_sid` with state CAS, capture the live pre-upgrade snapshot inside the CAS,
        // and clear `task_busy` BEFORE `session.send` so synchronous events target the upgraded session cleanly.
        let new_sid_saved = new_sid.clone();
        let old_sid_saved = old_sid.clone();
        let old_cwd_saved = old_cwd.clone();
        let final_cwd_saved = final_cwd.clone();
        let w_saved = w_marked;
        let prior_summary_saved = prior_summary.clone();
        let updated_fresh = self.store.update_task(&t.id, move |fresh| {
            if !fresh.state.accepts_messages()
                || fresh.manual
                || fresh.mode() != "repo"
                || fresh.session_id.as_deref() != Some(old_sid_saved.as_str())
            {
                return Ok(None);
            }
            let prev_snapshot = fresh.clone();
            let mut priors = fresh.spec["priorSessions"].as_array().cloned().unwrap_or_default();
            priors.push(json!({
                "sessionId": old_sid_saved,
                "mode": "repo",
                "cwd": old_cwd_saved,
                "summary": truncate(&prior_summary_saved, 400),
                "endedAt": now_ms(),
            }));
            fresh.spec["priorSessions"] = json!(priors);
            fresh.spec["mode"] = json!("worktree");
            fresh.session_id = Some(new_sid_saved);
            fresh.cwd = final_cwd_saved;
            fresh.worktree = Some(w_saved);
            fresh.state = TaskState::Working;
            fresh.started_at = Some(now_ms());
            fresh.last_report = None;
            Ok(Some((prev_snapshot, fresh.clone())))
        })?;
        let Some((prev_snapshot, fresh)) = updated_fresh else {
            let _ = self.rpc("session.delete", json!({"sessionId": new_sid})).await;
            let _ = self.rpc("git.worktreeRemove", json!({"path": wt_path, "force": true})).await;
            bail!("Task state changed concurrently before worktree upgrade completed");
        };
        *t = fresh;
        self.task_busy.lock().unwrap().remove(&t.id);

        if let Err(e) = self
            .rpc("session.send", json!({"sessionId": new_sid, "text": handoff_msg, "queue": true, "origin": ENGINE_ORIGIN}))
            .await
        {
            // Roll back SQLite FIRST so `session.delete`'s `session.removed` event does not race
            // and flip the task to `Stopped` before `prev_snapshot` is restored.
            let new_sid_check = new_sid.clone();
            let restored = self.store.update_task(&t.id, move |fresh| {
                if fresh.session_id.as_deref() == Some(new_sid_check.as_str()) && fresh.state == TaskState::Working {
                    fresh.session_id = prev_snapshot.session_id.clone();
                    fresh.cwd = prev_snapshot.cwd.clone();
                    fresh.worktree = prev_snapshot.worktree.clone();
                    fresh.spec = prev_snapshot.spec.clone();
                    fresh.state = prev_snapshot.state;
                    fresh.started_at = prev_snapshot.started_at;
                    fresh.last_report = prev_snapshot.last_report.clone();
                    return Ok(Some(fresh.clone()));
                }
                Ok(None)
            });
            if let Ok(Some(restored_row)) = restored {
                *t = restored_row;
                let _ = self.rpc("session.delete", json!({"sessionId": new_sid})).await;
                let _ = self.rpc("git.worktreeRemove", json!({"path": wt_path, "force": true})).await;
            }
            return Err(e);
        }

        self.store.resolve_attention(None, Some(&t.id), now_ms())?;
        self.settle_task_interactions(
            &t.id,
            super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
            "superseded",
            "system",
            "Upgraded to worktree",
            Some("Upgraded to worktree"),
        )
        .await;
        let _ = self.rpc("session.interrupt", json!({"sessionId": old_sid})).await;
        self.backend.emit_bot_event(json!({
            "type": "bots.taskUpgraded",
            "botId": c.id,
            "taskId": t.id,
            "oldSessionId": old_sid,
            "sessionId": new_sid,
        }));
        self.changed();
        Ok(json!({ "upgraded": true, "taskId": t.id, "mode": "worktree", "sessionId": new_sid, "branch": branch, "cwd": t.cwd }))
    }

    pub(super) async fn stop_task(&self, id: &str, bot_filter: Option<&str>) -> Result<()> {
        let t = self.store.task(id)?;
        if let Some(bf) = bot_filter {
            if t.bot_id != bf {
                bail!("Task not found: {id}");
            }
            if t.manual {
                bail!("Owner has taken over task {id} manually; do not stop it.");
            }
        }
        if t.state.is_terminal() {
            bail!("Task {id} is already ended ({})", t.state);
        }
        if let Some(sid) = &t.session_id {
            let _ = self.rpc("session.interrupt", json!({ "sessionId": sid })).await;
        }
        self.store.update_task(id, |fresh| {
            fresh.state = TaskState::Stopped;
            fresh.hold = true;
            fresh.ended_at = Some(now_ms());
            Ok(Some(()))
        })?;
        self.store.resolve_attention(None, Some(id), now_ms())?;
        let actor = if bot_filter.is_some() { "bot" } else { "owner (app)" };
        self.settle_task_interactions(
            id,
            super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
            "superseded",
            actor,
            "Task stopped",
            Some("Task stopped"),
        )
        .await;
        self.journal_task_completion(&t.bot_id, &t.id, "stopped", &t.title, "Stopped");
        self.release_task_desktop(&t).await;
        self.start_queued(&t.bot_id).await;
        self.changed();
        Ok(())
    }

    pub(super) async fn drop_worktree(&self, t: &mut TaskRow) -> bool {
        let Some(path) = t.worktree.as_ref().and_then(|w| w["path"].as_str()).map(str::to_string) else {
            return true;
        };
        let dirty = self
            .rpc("git.changes", json!({ "cwd": path }))
            .await
            .ok()
            .and_then(|v| v["files"].as_array().map(|a| !a.is_empty()))
            .unwrap_or(false);
        if dirty {
            let _ = self.store.update_task(&t.id, |fresh| {
                if let Some(w) = fresh.worktree.as_mut().and_then(Value::as_object_mut) {
                    w.insert("dirty".into(), json!(true));
                }
                Ok(Some(()))
            });
            return false;
        }
        if let Some(sid) = &t.session_id {
            let _ = self.rpc("session.kill", json!({ "sessionId": sid })).await;
        }
        match self.rpc("git.worktreeRemove", json!({ "path": path })).await {
            Ok(_) => {
                t.worktree = None;
                let _ = self.store.update_task(&t.id, |fresh| {
                    fresh.worktree = None;
                    Ok(Some(()))
                });
                true
            }
            Err(e) => {
                let err = format!("{e:#}");
                let _ = self.store.update_task(&t.id, |fresh| {
                    if let Some(w) = fresh.worktree.as_mut().and_then(Value::as_object_mut) {
                        w.insert("error".into(), json!(truncate(&err, 200)));
                    }
                    Ok(Some(()))
                });
                false
            }
        }
    }

    pub(super) async fn clean_task(&self, t: &mut TaskRow) {
        let adopted_sid = super::helpers::adopted_user_session_id(t).map(str::to_string);
        if let Some(sid) = &t.session_id {
            if adopted_sid.as_deref() == Some(sid.as_str()) {
                // Never delete the user's original adopted session; unbind only.
                let _ = self.rpc("session.setBot", json!({ "sessionId": sid, "bot": Value::Null })).await;
            } else {
                let _ = self.rpc("session.delete", json!({ "sessionId": sid })).await;
            }
        }
        if let Some(priors) = t.spec["priorSessions"].as_array() {
            for p in priors {
                if let Some(psid) = p["sessionId"].as_str() {
                    if adopted_sid.as_deref() == Some(psid) {
                        let _ = self.rpc("session.setBot", json!({ "sessionId": psid, "bot": Value::Null })).await;
                    } else {
                        let _ = self.rpc("session.delete", json!({ "sessionId": psid })).await;
                    }
                }
            }
        }
        let now = now_ms();
        t.session_id = None;
        t.cleaned_at = Some(now);
        let _ = self.store.update_task(&t.id, |fresh| {
            fresh.session_id = None;
            fresh.cleaned_at = Some(now);
            Ok(Some(()))
        });
    }
}
