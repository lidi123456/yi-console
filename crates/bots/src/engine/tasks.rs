use super::helpers::{
    attr, brief, is_already_exists, is_desktop_unavailable, is_not_git_repo, is_worktree_not_found, now_ms, phase1_handoff_text,
    task_uses_computer, truncate,
};
use super::{Engine, ENGINE_ORIGIN};
use crate::config::BotConfig;
use crate::prompt;
use crate::store::{EventRow, TaskRow, TaskState};
use crate::tools;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;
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

impl Engine {
    /// A ready, reviewing or blocked (`needsYou`) task that gets more to do goes back to work; its timeout counts from now.
    pub(super) fn reopen(&self, t: &mut TaskRow) -> Result<()> {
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
            self.changed();
        }
        Ok(())
    }

    /// Promote a `reviewing` task to `ready` for owner review, releasing its active slot and optionally notifying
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
        if notify {
            let summary = review_note
                .map(str::to_string)
                .or_else(|| t.last_report.as_ref().and_then(|r| r["summary"].as_str()).map(str::to_string))
                .unwrap_or_default();
            let text = if summary.is_empty() {
                format!("{}: pre-review complete, ready for your review", t.title)
            } else {
                format!("{} (ready for review): {}", t.title, truncate(&summary, 240))
            };
            self.attention(&t.bot_id, Some(&t.id), &text, "normal");
        }
        self.release_task_desktop(&t).await;
        self.start_queued_for_host(&t.bot_id, &t.host).await;
        self.changed();
        Ok(())
    }

    /// Atomically upgrade a read-only `repo` task in place to its own git worktree & phase-2 session (`handoffFrom`).
    /// Creates the worktree and new session first so any error leaves the phase-1 session completely intact.
    pub(super) async fn upgrade_task_to_worktree(&self, c: &BotConfig, t: &mut TaskRow, text: &str) -> Result<Value> {
        if t.mode() != "repo" {
            bail!("Only a read-only `repo` task can be upgraded to worktree mode (current mode: {}).", t.mode());
        }
        if t.workspace.is_empty() {
            bail!("This task has no repository workspace to create a worktree from.");
        }
        let configured = c.workspaces.iter().any(|w| w.host == t.host && w.cwd == t.workspace);
        let trust = self.turn_trust(&c.id);
        if !configured && (t.spec["adHoc"].as_bool() != Some(true) || trust < super::TurnTrust::Review) {
            bail!("Cannot upgrade to worktree outside configured workspaces.");
        }
        let old_sid = t.session_id.clone().ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "bots.taskSessionNotFound",
                "Task session not found",
            )
        })?;
        let old_cwd = t.cwd.clone();
        let want_cu = task_uses_computer(t);
        if want_cu {
            if let Some(other) = self.desktop_holder(&t.host, Some(&t.id))? {
                return Err(AppError::coded(
                    error_codes::BUSY,
                    "bots.desktopTaskBusy",
                    format!("Another desktop task \"{}\" is already running on this host; try again later", other.title),
                )
                .param("title", other.title.as_str())
                .into());
            }
            let cu = self.rpc(&t.host, "computerUse.status", json!({})).await?;
            if cu["supported"] == false || cu["status"] == "driverMissing" || cu["status"] == "desktopUnavailable" {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "bots.desktopUnavailableUpgrade",
                    "Desktop is currently unavailable; cannot upgrade this desktop task",
                )
                .into());
            }
        }

        // 1. Create the worktree first; if this fails (e.g. non-git dir), the phase-1 session stays untouched
        let w = self.rpc(&t.host, "git.worktreeAdd", worktree_add_payload(t)).await.map_err(|e| {
            AppError::coded(
                error_codes::INTERNAL,
                "bots.worktreeCreateFailed",
                format!("Failed to create worktree (previous session unchanged): {e:#}"),
            )
            .param_cause("cause", yi_client::error_detail(&e), format!("{e:#}"))
        })?;
        let wt_path = w["path"]
            .as_str()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INTERNAL,
                    "bots.worktreePathMissing",
                    "Worktree path missing from host response",
                )
            })?
            .to_string();
        let branch = w["branch"].as_str().map(str::to_string);

        // 2. Build phase-2 system prompt (worktree rules + matched SOP + repo memories)
        let sop = t.spec["sop"].as_str().and_then(|id| c.sop_by_id(id)).filter(|s| s.enabled);
        let sop_ver = sop.map(|s| s.version.max(1));
        let memories = self.store.memories_for_task(&c.id, &t.host, &t.workspace).unwrap_or_default();
        let env = prompt::TaskEnv {
            mode: "worktree",
            host: &t.host,
            cwd: &wt_path,
            workspace: &t.workspace,
            branch: branch.as_deref(),
            connector: t.is_connector(),
            sop,
            memories: &memories,
        };
        let task_prompt = prompt::task_prompt_for(c, Some(&env));

        // 3. Create the phase-2 session without `prompt` (so the handoff message can carry `origin: bot-engine`)
        //    and link it via `handoffFrom` so both sessions show a clickable handoff card
        let task_mcp = json!([tools::task_client_mcp(&self.identity.client_id, sop)]);
        let mcp_digest = task_mcp.to_string();
        let create = self
            .rpc(
                &t.host,
                "session.create",
                json!({
                    "tool": t.spec["tool"],
                    "cwd": wt_path,
                    "title": t.title,
                    "model": t.spec["model"],
                    "effort": t.spec["effort"],
                    "permissionMode": c.task.permission_mode,
                    "accountId": t.spec["accountId"].as_str().or(c.task.account_id.as_deref()),
                    "appendSystemPrompt": task_prompt,
                    "clientMcp": task_mcp,
                    "bot": self.link(c, "task", Some(&t.id)),
                    "computerUse": want_cu,
                    "handoffFrom": old_sid,
                }),
            )
            .await;
        let info = match create {
            Ok(info) => info,
            Err(e) => {
                // Roll back the freshly created worktree on session creation failure
                let _ = self.rpc(&t.host, "git.worktreeRemove", json!({"path": wt_path, "force": true})).await;
                return Err(AppError::coded(
                    error_codes::INTERNAL,
                    "bots.worktreeSessionCreateFailed",
                    format!("Failed to create worktree phase session (rolled back): {e:#}"),
                )
                .param_cause("cause", yi_client::error_detail(&e), format!("{e:#}"))
                .into());
            }
        };
        let new_sid = info["id"]
            .as_str()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INTERNAL,
                    "bots.worktreeSessionMissingId",
                    "Failed to create worktree phase session",
                )
            })?
            .to_string();
        let final_cwd = info["cwd"].as_str().map(str::to_string).unwrap_or(wt_path);

        // 4. Preserve full phase-1 findings & decision for phase-2 handoff
        let prior_summary = t.last_report.as_ref().and_then(|r| r["summary"].as_str()).unwrap_or("").to_string();
        let prior_context = phase1_handoff_text(t);
        let events: Vec<EventRow> = t.event_ids.iter().filter_map(|id| self.store.event(id).ok()).collect();
        let mut next_t = t.clone();
        next_t.cwd = final_cwd.clone();
        next_t.worktree = Some(w.clone());
        next_t.spec["mode"] = json!("worktree");
        let base_brief = brief(&next_t, &events, &|id| self.instance_label(id));
        let handoff_msg = format!(
            "{base_brief}\n\n<previous-phase mode=\"repo\" session=\"{old_sid}\">\n{prior_context}\n</previous-phase>\n\n<bot-message>\n{text}\n</bot-message>"
        );
        if let Err(e) = self
            .rpc(&t.host, "session.send", json!({"sessionId": new_sid, "text": handoff_msg, "queue": true, "origin": ENGINE_ORIGIN}))
            .await
        {
            let _ = self.rpc(&t.host, "session.delete", json!({"sessionId": new_sid})).await;
            let _ = self.rpc(&t.host, "git.worktreeRemove", json!({"path": final_cwd, "force": true})).await;
            return Err(AppError::coded(
                error_codes::INTERNAL,
                "bots.worktreePromptSendFailed",
                format!("Failed to send worktree phase instructions (rolled back): {e:#}"),
            )
            .param_cause("cause", yi_client::error_detail(&e), format!("{e:#}"))
            .into());
        }

        // 5. Commit the atomic switch on the same TaskRow BEFORE touching the old session
        let new_sid_saved = new_sid.clone();
        let old_sid_saved = old_sid.clone();
        let fresh = self
            .store
            .update_task(&t.id, move |fresh| {
                let mut priors = fresh.spec["priorSessions"].as_array().cloned().unwrap_or_default();
                priors.push(json!({
                    "sessionId": old_sid_saved,
                    "mode": "repo",
                    "cwd": old_cwd,
                    "summary": truncate(&prior_summary, 400),
                    "endedAt": now_ms(),
                }));
                fresh.spec["priorSessions"] = json!(priors);
                fresh.spec["priorSummary"] = json!(truncate(&prior_summary, 1000));
                fresh.spec["mode"] = json!("worktree");
                fresh.spec["pendingBrief"] = json!(false);
                if let Some(v) = sop_ver {
                    fresh.spec["sopVersion"] = json!(v);
                    fresh.spec["sopNotifiedVersion"] = json!(v);
                }
                fresh.session_id = Some(new_sid_saved);
                fresh.cwd = final_cwd;
                fresh.worktree = Some(w);
                fresh.state = TaskState::Working;
                fresh.started_at = Some(now_ms());
                fresh.last_report = None;
                // Critical: new session's event seq starts at 1, so reset seen_seq for offline catch_up
                fresh.seen_seq = 0;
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
        *t = fresh;
        self.synced_task_mcp.lock().unwrap().insert((t.id.clone(), new_sid.clone()), mcp_digest);
        self.store.resolve_attention(None, Some(&t.id), now_ms())?;
        self.task_busy.lock().unwrap().remove(&t.id);

        // 6. Quietly retire the old session: strip client MCP so stale calls can't fire, interrupt without deleting
        //    (keeps phase-1 history inspectable; cleaned up with the task in clean_task / delete_bot)
        let _ = self.rpc(&t.host, "session.setClientMcp", json!({"sessionId": old_sid, "clientMcp": []})).await;
        let _ = self.rpc(&t.host, "session.interrupt", json!({"sessionId": old_sid})).await;

        // 7. Notify UI to follow the upgraded session if the user is viewing phase 1
        if let Ok(h) = self.hub() {
            h.emit_event(json!({
                "type": "bots.taskUpgraded",
                "botId": c.id,
                "taskId": t.id,
                "host": t.host,
                "oldSessionId": old_sid,
                "sessionId": new_sid,
            }));
        }
        self.changed();
        Ok(json!({
            "upgraded": true,
            "taskId": t.id,
            "mode": "worktree",
            "sessionId": new_sid,
            "branch": branch,
            "cwd": t.cwd,
        }))
    }

    /// Another computer-use task currently holding `host`'s desktop (`working`, `needsYou`, or `reviewing`).
    pub(super) fn desktop_holder(&self, host: &str, except_task: Option<&str>) -> Result<Option<TaskRow>> {
        Ok(self
            .store
            .active_tasks()?
            .into_iter()
            .find(|x| except_task != Some(x.id.as_str()) && x.host == host && x.state != TaskState::Queued && task_uses_computer(x)))
    }

    /// Make sure `host`'s desktop is unlocked, available and free before sending a turn to a computer-use task.
    pub(super) async fn check_task_desktop_ready(&self, t: &TaskRow) -> Result<()> {
        if !task_uses_computer(t) {
            return Ok(());
        }
        if let Some(other) = self.desktop_holder(&t.host, Some(&t.id))? {
            return Err(AppError::coded(
                error_codes::BUSY,
                "bots.desktopTaskBusy",
                format!("Another desktop task \"{}\" is already running on this host; try again later", other.title),
            )
            .param("title", other.title.as_str())
            .into());
        }
        let sid = t.session_id.as_deref().ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "bots.taskSessionNotFound",
                "Task session not found",
            )
        })?;
        let cu = self.rpc(&t.host, "computerUse.status", json!({"sessionId": sid})).await?;
        if cu["supported"] == false {
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.computerUseUnsupported",
                "Computer use is only supported on Windows x64 and macOS",
            )
            .into());
        }
        if cu["status"] == "driverMissing" {
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.desktopDriverMissing",
                "Desktop driver is missing on the remote computer",
            )
            .into());
        }
        if cu["status"] == "desktopUnavailable" {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.desktopUnavailable",
                "Desktop is unavailable; sign in and unlock the remote computer first",
            )
            .into());
        }
        if cu["enabled"] != true {
            let enabled = self.rpc(&t.host, "session.computerUse", json!({"sessionId": sid, "action": "enable"})).await?;
            if enabled["status"] == "permissionsRequired" {
                return Err(AppError::coded(
                    error_codes::FORBIDDEN,
                    "bots.macDesktopPermissionsRequired",
                    "Enable Accessibility and Screen Recording permissions for Cua Driver in System Settings on the remote Mac",
                )
                .into());
            }
        } else if cu["status"] == "permissionsRequired" {
            return Err(AppError::coded(
                error_codes::FORBIDDEN,
                "bots.macDesktopPermissionsRequired",
                "Enable Accessibility and Screen Recording permissions for Cua Driver in System Settings on the remote Mac",
            )
            .into());
        }
        Ok(())
    }

    /// Ensure an existing task session has up-to-date `yi_task` tools and offline SOP/guide snapshots.
    pub(super) async fn ensure_task_client_mcp(&self, t: &TaskRow) -> Result<()> {
        let Some(sid) = t.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let bot = self.store.bot(&t.bot_id)?;
        let sop = t.spec["sop"].as_str().and_then(|id| bot.config.sop_by_id(id)).filter(|s| s.enabled);
        let mcp = json!([tools::task_client_mcp(&self.identity.client_id, sop)]);
        let digest = mcp.to_string();
        let key = (t.id.clone(), sid.to_string());
        if self.synced_task_mcp.lock().unwrap().get(&key).is_some_and(|prev| prev == &digest) {
            return Ok(());
        }
        self.rpc(&t.host, "session.setClientMcp", json!({"sessionId": sid, "clientMcp": mcp}))
            .await?;
        self.synced_task_mcp.lock().unwrap().insert(key, digest);
        Ok(())
    }

    /// Compute a pending `<sop-updated>` directive without advancing persisted `sopNotifiedVersion`.
    /// The caller only advances `sopNotifiedVersion` after `session.send` succeeds.
    fn pending_sop_update_note(&self, t: &TaskRow) -> Option<(String, u32, String)> {
        let sop_id = t.spec["sop"].as_str()?;
        let bot = self.store.bot(&t.bot_id).ok()?;
        let sop = bot.config.sop_by_id(sop_id).filter(|s| s.enabled)?;
        let target_ver = sop.version.max(1);
        let seen = t.spec["sopVersion"].as_u64().unwrap_or(1) as u32;
        let notified = t.spec["sopNotifiedVersion"].as_u64().unwrap_or(seen as u64) as u32;
        if target_ver <= seen || target_ver <= notified {
            return None;
        }
        let xml = format!(
            "<sop-updated id=\"{}\" name=\"{}\" from=\"v{seen}\" to=\"v{target_ver}\">The owner updated SOP \"{}\" from v{seen} to v{target_ver} while this task was in progress. Call `sop_get(id=\"{}\")` to read the latest procedure and delivery criteria before continuing or reporting ready.</sop-updated>",
            attr(&sop.id),
            attr(&sop.name),
            sop.name,
            sop.id,
        );
        Some((sop.id.clone(), target_ver, xml))
    }

    /// Send a message to a working, blocked or ready task, enabling desktop access (and sending a held initial brief) first when needed.
    pub(super) async fn send_to_task(&self, t: &mut TaskRow, text: String) -> Result<()> {
        let sid = t.session_id.clone().filter(|_| t.state.accepts_messages()).ok_or_else(|| {
            AppError::coded(
                error_codes::CONFLICT,
                "bots.taskEnded",
                "Task has already ended",
            )
        })?;
        self.check_task_desktop_ready(t).await?;
        let pending_brief = t.spec["pendingBrief"].as_bool().unwrap_or(false);
        self.reopen(t)?;
        let sop_update = self.pending_sop_update_note(t);
        if sop_update.is_some() {
            // Pre-upgrade sessions must have `sop_get` registered BEFORE `<sop-updated>` instructs them to call it.
            self.ensure_task_client_mcp(t).await?;
        } else {
            let _ = self.ensure_task_client_mcp(t).await;
        }
        if pending_brief {
            if let Some(fresh) = self.store.update_task(&t.id, |fresh| {
                fresh.spec["pendingBrief"] = json!(false);
                Ok(Some(fresh.clone()))
            })? {
                *t = fresh;
            }
            let events: Vec<EventRow> = t.event_ids.iter().filter_map(|id| self.store.event(id).ok()).collect();
            let initial = brief(t, &events, &|id| self.instance_label(id));
            self.rpc(&t.host, "session.send", json!({"sessionId": sid, "text": initial, "queue": true})).await?;
        }
        let sop_note = sop_update.as_ref().map(|(_, _, xml)| xml.clone());
        let outgoing = match (sop_note, text.is_empty()) {
            (Some(n), false) => format!("{n}\n\n{text}"),
            (Some(n), true) => n,
            (None, _) => text,
        };
        if !outgoing.is_empty() {
            self.rpc(&t.host, "session.send", json!({"sessionId": sid, "text": outgoing, "queue": true, "origin": ENGINE_ORIGIN}))
                .await?;
            if let Some((sop_id, target_ver, _)) = sop_update {
                let expected_sid = sid.clone();
                if let Ok(Some(fresh)) = self.store.update_task(&t.id, move |fresh| {
                    if fresh.session_id.as_deref() != Some(expected_sid.as_str())
                        || fresh.spec["sop"].as_str() != Some(sop_id.as_str())
                    {
                        return Ok(None);
                    }
                    let cur = fresh.spec["sopNotifiedVersion"].as_u64().unwrap_or(0) as u32;
                    if target_ver <= cur {
                        return Ok(None);
                    }
                    fresh.spec["sopNotifiedVersion"] = json!(target_ver);
                    Ok(Some(fresh.clone()))
                }) {
                    *t = fresh;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn release_task_desktop(&self, t: &TaskRow) {
        if task_uses_computer(t) && t.state.is_terminal() {
            if let Some(sid) = &t.session_id {
                let _ = self.rpc(&t.host, "session.computerUse", json!({"sessionId": sid, "action": "stop"})).await;
            }
        }
    }

    // ---------- task lifecycle ----------

    /// Start a queued task if there is room (and the host's desktop is free when it uses computer use); returns its state
    pub(super) async fn try_start(&self, task_id: &str) -> Result<TaskState> {
        if !self.starting_tasks.lock().unwrap().insert(task_id.to_string()) {
            return Ok(TaskState::Queued);
        }
        struct StartGuard<'a> {
            set: &'a Mutex<HashSet<String>>,
            id: String,
        }
        impl Drop for StartGuard<'_> {
            fn drop(&mut self) {
                self.set.lock().unwrap().remove(&self.id);
            }
        }
        let _guard = StartGuard { set: &self.starting_tasks, id: task_id.to_string() };

        let t = self.store.task(task_id)?;
        if t.state != TaskState::Queued || t.hold {
            return Ok(t.state);
        }
        let c = self.store.bot(&t.bot_id)?.config;
        let running = self
            .store
            .active_tasks()?
            .iter()
            .filter(|x| x.bot_id == t.bot_id && x.state != TaskState::Queued)
            .count() as u32;
        if running >= c.task.max_concurrent {
            return Ok(TaskState::Queued);
        }
        if task_uses_computer(&t) && self.desktop_holder(&t.host, Some(&t.id))?.is_some() {
            return Ok(TaskState::Queued);
        }
        match self.start_task(&c, t.clone()).await {
            Ok(state) => Ok(state),
            Err(e) => {
                let _ = self.store.update_task(task_id, |fresh| {
                    if fresh.state == TaskState::Queued && !fresh.hold && fresh.session_id.is_none() {
                        fresh.state = TaskState::Failed;
                        fresh.ended_at = Some(now_ms());
                        fresh.last_report = Some(json!({"state": "failed", "summary": format!("Could not start: {e:#}"), "at": now_ms()}));
                        return Ok(Some(()));
                    }
                    Ok(None)
                });
                Err(AppError::coded(
                    error_codes::INTERNAL,
                    "bots.taskStartFailed",
                    format!("Could not start the task: {e:#}"),
                )
                .param_cause("cause", yi_client::error_detail(&e), format!("{e:#}"))
                .into())
            }
        }
    }

    async fn abort_if_task_unstartable(
        &self,
        id: &str,
        host: &str,
        created_session: Option<&str>,
        created_worktree: Option<&str>,
    ) -> Option<TaskState> {
        let state = match self.store.task(id) {
            Ok(f) if f.state == TaskState::Queued && !f.hold && f.session_id.is_none() => return None,
            Ok(f) => f.state,
            Err(_) => TaskState::Stopped,
        };
        if let Some(sid) = created_session {
            let _ = self.rpc(host, "session.delete", json!({"sessionId": sid})).await;
        }
        if let Some(wp) = created_worktree {
            let _ = self.rpc(host, "git.worktreeRemove", json!({"path": wp, "force": false})).await;
        }
        Some(state)
    }

    async fn start_task(&self, c: &BotConfig, mut t: TaskRow) -> Result<TaskState> {
        let mut mode = t.mode().to_string();
        let mut cwd = if mode == "scratch" {
            let dir = super::helpers::scratch_dir(&t.bot_id, &t.id);
            match self.rpc(&t.host, "fs.mkdir", json!({"path": &dir})).await {
                Ok(r) => r["path"].as_str().map(str::to_string).unwrap_or(dir),
                Err(e) if is_already_exists(&e) => dir,
                Err(e) => return Err(e),
            }
        } else {
            t.workspace.clone()
        };
        let mut created_worktree: Option<String> = None;
        if mode == "worktree" {
            match self.rpc(&t.host, "git.worktreeAdd", worktree_add_payload(&t)).await {
                Ok(w) => {
                    cwd = w["path"].as_str().unwrap_or(&cwd).to_string();
                    created_worktree = Some(cwd.clone());
                    t.worktree = Some(w);
                }
                Err(e) if is_not_git_repo(&e) => {
                    mode = "repo".into();
                    t.spec["mode"] = json!("repo");
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(st) = self.abort_if_task_unstartable(&t.id, &t.host, None, created_worktree.as_deref()).await {
            return Ok(st);
        }
        let branch = t.worktree.as_ref().and_then(|w| w["branch"].as_str()).map(str::to_string);
        let sop = t.spec["sop"].as_str().and_then(|id| c.sop_by_id(id)).filter(|s| s.enabled);
        let sop_ver = sop.map(|s| s.version.max(1));
        let memories = self.store.memories_for_task(&c.id, &t.host, &t.workspace).unwrap_or_default();
        let env = prompt::TaskEnv {
            mode: &mode,
            host: &t.host,
            cwd: &cwd,
            workspace: &t.workspace,
            branch: branch.as_deref(),
            connector: t.is_connector(),
            sop,
            memories: &memories,
        };
        let task_prompt = prompt::task_prompt_for(c, Some(&env));
        let want_cu = task_uses_computer(&t);
        if want_cu {
            let cu = match self.rpc(&t.host, "computerUse.status", json!({})).await {
                Ok(cu) => cu,
                Err(e) => {
                    if let Some(wp) = created_worktree.as_deref() {
                        let _ = self.rpc(&t.host, "git.worktreeRemove", json!({"path": wp, "force": false})).await;
                    }
                    return Err(e);
                }
            };
            if let Some(st) = self.abort_if_task_unstartable(&t.id, &t.host, None, created_worktree.as_deref()).await {
                return Ok(st);
            }
            if cu["supported"] == false {
                if let Some(wp) = created_worktree.as_deref() {
                    let _ = self.rpc(&t.host, "git.worktreeRemove", json!({"path": wp, "force": false})).await;
                }
                return Err(AppError::coded(
                    error_codes::UNSUPPORTED,
                    "bots.computerUseUnsupported",
                    "Computer use is only supported on Windows x64 and macOS",
                )
                .into());
            }
            if cu["status"] == "driverMissing" {
                if let Some(wp) = created_worktree.as_deref() {
                    let _ = self.rpc(&t.host, "git.worktreeRemove", json!({"path": wp, "force": false})).await;
                }
                return Err(AppError::coded(
                    error_codes::UNSUPPORTED,
                    "bots.desktopDriverMissing",
                    "Desktop driver is missing on the remote computer",
                )
                .into());
            }
            if cu["status"] == "desktopUnavailable" {
                return self.park_desktop_unavailable(c, t, cwd).await;
            }
        }
        t.cwd = cwd.clone();
        let events: Vec<EventRow> = t.event_ids.iter().filter_map(|id| self.store.event(id).ok()).collect();
        let brief = brief(&t, &events, &|id| self.instance_label(id));
        let task_mcp = json!([tools::task_client_mcp(&self.identity.client_id, sop)]);
        let mcp_digest = task_mcp.to_string();
        let create = self
            .rpc(
                &t.host,
                "session.create",
                json!({
                    "tool": t.spec["tool"],
                    "cwd": cwd,
                    "title": t.title,
                    "model": t.spec["model"],
                    "effort": t.spec["effort"],
                    "permissionMode": c.task.permission_mode,
                    "accountId": t.spec["accountId"].as_str().or(c.task.account_id.as_deref()),
                    "appendSystemPrompt": task_prompt,
                    "clientMcp": task_mcp,
                    "bot": self.link(c, "task", Some(&t.id)),
                    "computerUse": want_cu,
                    "prompt": brief,
                }),
            )
            .await;
        let info = match create {
            Ok(info) => info,
            Err(e) if want_cu && is_desktop_unavailable(&e) => return self.park_desktop_unavailable(c, t, cwd).await,
            Err(e) => {
                if let Some(wp) = created_worktree.as_deref() {
                    let _ = self.rpc(&t.host, "git.worktreeRemove", json!({"path": wp, "force": false})).await;
                }
                return Err(e);
            }
        };
        let sid = info["id"].as_str().map(str::to_string);
        if let Some(st) = self.abort_if_task_unstartable(&t.id, &t.host, sid.as_deref(), created_worktree.as_deref()).await {
            return Ok(st);
        }
        let wt = t.worktree;
        let mode_val = t.spec["mode"].clone();
        let final_cwd = info["cwd"].as_str().map(str::to_string).unwrap_or(cwd);
        let sid_for_mcp = sid.clone();
        self.store.update_task(&t.id, |fresh| {
            fresh.worktree = wt;
            fresh.spec["mode"] = mode_val;
            if let Some(v) = sop_ver {
                fresh.spec["sopVersion"] = json!(v);
                fresh.spec["sopNotifiedVersion"] = json!(v);
            }
            fresh.session_id = sid;
            fresh.cwd = final_cwd;
            fresh.state = TaskState::Working;
            fresh.started_at = Some(now_ms());
            Ok(Some(()))
        })?;
        if let Some(sid_str) = sid_for_mcp {
            self.synced_task_mcp.lock().unwrap().insert((t.id.clone(), sid_str), mcp_digest);
        }
        self.changed();
        Ok(TaskState::Working)
    }

    /// The host's desktop is locked or not signed in: create an idle task session without sending the prompt yet and
    /// wait in `needsYou` until the owner unlocks it and continues.
    async fn park_desktop_unavailable(&self, c: &BotConfig, t: TaskRow, cwd: String) -> Result<TaskState> {
        let mode = t.mode().to_string();
        let created_worktree = t.worktree.as_ref().and_then(|w| w["path"].as_str()).map(str::to_string);
        let branch = t.worktree.as_ref().and_then(|w| w["branch"].as_str()).map(str::to_string);
        let sop = t.spec["sop"].as_str().and_then(|id| c.sop_by_id(id)).filter(|s| s.enabled);
        let sop_ver = sop.map(|s| s.version.max(1));
        let memories = self.store.memories_for_task(&c.id, &t.host, &t.workspace).unwrap_or_default();
        let env = prompt::TaskEnv {
            mode: &mode,
            host: &t.host,
            cwd: &cwd,
            workspace: &t.workspace,
            branch: branch.as_deref(),
            connector: t.is_connector(),
            sop,
            memories: &memories,
        };
        let task_mcp = json!([tools::task_client_mcp(&self.identity.client_id, sop)]);
        let mcp_digest = task_mcp.to_string();
        let info = match self
            .rpc(
                &t.host,
                "session.create",
                json!({
                    "tool": t.spec["tool"],
                    "cwd": cwd,
                    "title": t.title,
                    "model": t.spec["model"],
                    "effort": t.spec["effort"],
                    "permissionMode": c.task.permission_mode,
                    "accountId": t.spec["accountId"].as_str().or(c.task.account_id.as_deref()),
                    "appendSystemPrompt": prompt::task_prompt_for(c, Some(&env)),
                    "clientMcp": task_mcp,
                    "bot": self.link(c, "task", Some(&t.id)),
                }),
            )
            .await
        {
            Ok(info) => info,
            Err(e) => {
                if let Some(wp) = created_worktree.as_deref() {
                    let _ = self.rpc(&t.host, "git.worktreeRemove", json!({"path": wp, "force": false})).await;
                }
                return Err(e);
            }
        };
        let sid = info["id"].as_str().map(str::to_string);
        if let Some(st) = self.abort_if_task_unstartable(&t.id, &t.host, sid.as_deref(), created_worktree.as_deref()).await {
            return Ok(st);
        }
        let summary = "The desktop on the host is locked or unavailable.";
        let question = "Unlock or sign in to the desktop on the host, then continue this task.";
        let wt = t.worktree;
        let mode_val = t.spec["mode"].clone();
        let final_cwd = info["cwd"].as_str().map(str::to_string).unwrap_or(cwd);
        let sid_for_mcp = sid.clone();
        let fresh = self
            .store
            .update_task(&t.id, |fresh| {
                fresh.worktree = wt;
                fresh.spec["mode"] = mode_val;
                if let Some(v) = sop_ver {
                    fresh.spec["sopVersion"] = json!(v);
                    fresh.spec["sopNotifiedVersion"] = json!(v);
                }
                fresh.session_id = sid;
                fresh.cwd = final_cwd;
                fresh.state = TaskState::NeedsYou;
                fresh.started_at = Some(now_ms());
                fresh.spec["pendingBrief"] = json!(true);
                fresh.last_report = Some(json!({"state": "blocked", "summary": summary, "question": question, "at": now_ms()}));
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
        if let Some(sid_str) = sid_for_mcp {
            self.synced_task_mcp.lock().unwrap().insert((t.id.clone(), sid_str), mcp_digest);
        }
        self.attention(
            &fresh.bot_id,
            Some(&fresh.id),
            &format!("{}: remote desktop is locked or unavailable; unlock it and click Continue", fresh.title),
            "normal",
        );
        self.push(
            &fresh.bot_id,
            format!("<report task=\"{}\" title=\"{}\" state=\"blocked\">\n{summary}\nQuestion: {question}\n</report>", fresh.id, attr(&fresh.title)),
            true,
        );
        self.changed();
        Ok(TaskState::NeedsYou)
    }

    pub(super) async fn start_queued(&self, bot_id: &str) {
        for t in self.store.active_tasks().unwrap_or_default() {
            if t.bot_id == bot_id && t.state == TaskState::Queued {
                let _ = self.try_start(&t.id).await;
            }
        }
    }

    pub(super) async fn start_queued_for_host(&self, bot_id: &str, host: &str) {
        for t in self.store.active_tasks().unwrap_or_default() {
            if t.state == TaskState::Queued && (t.bot_id == bot_id || (t.host == host && self.store.bot(&t.bot_id).is_ok_and(|b| b.config.enabled))) {
                let _ = self.try_start(&t.id).await;
            }
        }
    }

    pub async fn stop_task(&self, id: &str, bot_id: Option<&str>) -> Result<()> {
        let t = self.store.task(id)?;
        if bot_id.is_some_and(|b| b != t.bot_id) {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "bots.taskNotFound",
                format!("Task not found: {id}"),
            )
            .param("id", id)
            .into());
        }
        if t.state.is_in_flight() {
            if let Some(sid) = &t.session_id {
                let _ = self.rpc(&t.host, "session.interrupt", json!({"sessionId": sid})).await;
            }
        }
        let Ok(Some(fresh)) = self.store.update_task(id, |fresh| {
            if fresh.state.is_terminal() {
                return Ok(None);
            }
            fresh.state = TaskState::Stopped;
            fresh.hold = true;
            fresh.ended_at = Some(now_ms());
            Ok(Some(fresh.clone()))
        }) else {
            return Ok(());
        };
        self.store.resolve_attention(None, Some(id), now_ms())?;
        self.release_task_desktop(&fresh).await;
        self.start_queued_for_host(&fresh.bot_id, &fresh.host).await;
        self.changed();
        Ok(())
    }

    /// Removes an ended task's worktree when nothing in it is uncommitted; the branch stays. Marks it `dirty` (kept
    /// for the owner) or `error` otherwise. True when the task has no worktree left.
    pub(super) async fn drop_worktree(&self, t: &mut TaskRow) -> bool {
        if !t.state.is_terminal() {
            return false;
        }
        let Some(path) = t.worktree.as_ref().and_then(|w| w["path"].as_str()).map(str::to_string) else { return true };
        let mark = |row: &mut TaskRow, k: &str, v: Value| {
            if let Some(w) = row.worktree.as_mut() {
                w[k] = v;
            }
        };
        let same_ended_wt = |fresh: &TaskRow| {
            fresh.state.is_terminal()
                && fresh.worktree.as_ref().and_then(|w| w["path"].as_str()) == Some(path.as_str())
        };
        if let Ok(c) = self.rpc(&t.host, "git.changes", json!({"cwd": path, "diff": false})).await {
            if c["files"].as_array().is_some_and(|f| !f.is_empty()) {
                let Ok(Some(fresh)) = self.store.update_task(&t.id, |fresh| {
                    if !same_ended_wt(fresh) {
                        return Ok(None);
                    }
                    mark(fresh, "dirty", json!(true));
                    Ok(Some(fresh.clone()))
                }) else {
                    return false;
                };
                *t = fresh;
                return false;
            }
        }
        let Ok(fresh_before_kill) = self.store.task(&t.id) else { return false };
        if !same_ended_wt(&fresh_before_kill) {
            return false;
        }
        // The task's tool process runs inside the worktree; on Windows its directory can't be deleted while it lives
        if let Some(sid) = &fresh_before_kill.session_id {
            let _ = self.rpc(&fresh_before_kill.host, "session.kill", json!({"sessionId": sid})).await;
        }
        let Ok(fresh_before_rm) = self.store.task(&t.id) else { return false };
        if !same_ended_wt(&fresh_before_rm) {
            return false;
        }
        let args = json!({"path": path, "force": false});
        let mut r = self.rpc(&fresh_before_rm.host, "git.worktreeRemove", args.clone()).await;
        if r.is_err() {
            // Child processes may take a moment to let go of the directory
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let Ok(fresh_retry) = self.store.task(&t.id) else { return false };
            if !same_ended_wt(&fresh_retry) {
                return false;
            }
            r = self.rpc(&fresh_retry.host, "git.worktreeRemove", args).await;
        }
        let Ok(Some((gone, fresh))) = self.store.update_task(&t.id, |fresh| {
            if !same_ended_wt(fresh) {
                return Ok(None);
            }
            let gone = match &r {
                Ok(_) => true,
                // Removed by hand already
                Err(e) if is_worktree_not_found(e) => true,
                Err(e) => {
                    mark(fresh, "error", json!(e.to_string()));
                    false
                }
            };
            if gone {
                fresh.worktree = None;
            }
            Ok(Some((gone, fresh.clone())))
        }) else {
            return false;
        };
        *t = fresh;
        gone
    }

    /// Deletes an ended task's session (and any superseded prior-phase sessions); the task row stays with its title, result and events
    pub(super) async fn clean_task(&self, t: &mut TaskRow) {
        let Ok(fresh0) = self.store.task(&t.id) else { return };
        if !fresh0.state.is_terminal() || fresh0.cleaned_at.is_some() {
            return;
        }
        if let Some(sid) = &fresh0.session_id {
            let _ = self.rpc(&fresh0.host, "session.delete", json!({"sessionId": sid})).await;
        }
        if let Some(priors) = fresh0.spec["priorSessions"].as_array() {
            for p in priors {
                if let Some(psid) = p["sessionId"].as_str().filter(|s| !s.is_empty()) {
                    let _ = self.rpc(&fresh0.host, "session.delete", json!({"sessionId": psid})).await;
                }
            }
        }
        if let Ok(Some(fresh)) = self.store.update_task(&t.id, |fresh| {
            if !fresh.state.is_terminal() {
                return Ok(None);
            }
            fresh.session_id = None;
            fresh.cleaned_at = Some(now_ms());
            Ok(Some(fresh.clone()))
        }) {
            *t = fresh;
        }
    }

    /// Delete a Bot, optionally removing its session, all task sessions and clean worktrees.
    /// Returns the paths of task worktrees kept because they have uncommitted changes.
    pub(super) async fn delete_bot(&self, id: &str, delete_sessions: bool) -> Result<Vec<String>> {
        let b = self.store.bot(id)?;
        // Pause immediately so ticks, triggers and inbox delivery ignore this Bot while we clean up
        if b.config.enabled {
            let mut off = b.config.clone();
            off.enabled = false;
            let _ = self.store.save_bot(&off, now_ms());
        }
        self.bots.lock().unwrap().remove(id);

        let mut kept_worktrees: Vec<String> = vec![];
        if delete_sessions {
            let tasks = self.store.bot_tasks(id)?;
            {
                let mut busy = self.task_busy.lock().unwrap();
                for t in &tasks {
                    busy.remove(&t.id);
                }
            }
            let mut dead_hosts: HashSet<String> = HashSet::new();
            let mut deleted: HashSet<(String, String)> = HashSet::new();

            for mut t in tasks {
                if dead_hosts.contains(&t.host) {
                    continue;
                }
                if let Ok(hub) = self.hub() {
                    if !hub.connected(&t.host) && hub.call("hosts.connect", json!({"id": t.host})).await.is_err() {
                        dead_hosts.insert(t.host.clone());
                        continue;
                    }
                    // Stop an active process before inspecting / removing its worktree
                    if t.worktree.is_some() {
                        if let Some(sid) = &t.session_id {
                            let _ = hub.host_rpc(&t.host, "session.kill", json!({"sessionId": sid})).await;
                        }
                        if !self.drop_worktree(&mut t).await {
                            if let Some(p) = t.worktree.as_ref().filter(|w| w["dirty"] == true).and_then(|w| w["path"].as_str()) {
                                kept_worktrees.push(p.to_string());
                            }
                        }
                    }
                    if let Some(sid) = &t.session_id {
                        if deleted.insert((t.host.clone(), sid.clone())) {
                            let _ = hub.host_rpc(&t.host, "session.delete", json!({"sessionId": sid})).await;
                        }
                    }
                    if let Some(priors) = t.spec["priorSessions"].as_array() {
                        for p in priors {
                            if let Some(psid) = p["sessionId"].as_str().filter(|s| !s.is_empty()) {
                                if deleted.insert((t.host.clone(), psid.to_string())) {
                                    let _ = hub.host_rpc(&t.host, "session.delete", json!({"sessionId": psid})).await;
                                }
                            }
                        }
                    }
                }
            }

            // Delete the Bot's own session after task sessions so its default directory can be removed cleanly
            if let Some(sr) = &b.session {
                if !dead_hosts.contains(&sr.host) {
                    if let Ok(hub) = self.hub() {
                        if hub.connected(&sr.host) || hub.call("hosts.connect", json!({"id": sr.host})).await.is_ok() {
                            if deleted.insert((sr.host.clone(), sr.session_id.clone())) {
                                let _ = hub.host_rpc(&sr.host, "session.delete", json!({"sessionId": sr.session_id})).await;
                            }
                        } else {
                            dead_hosts.insert(sr.host.clone());
                        }
                    }
                }
            }

            // Also sweep connected hosts for any orphaned sessions of this Bot (e.g. from an earlier host switch)
            if let Ok(hub) = self.hub() {
                if let Ok(v) = hub.call("hosts.list", json!({})).await {
                    for entry in v["hosts"].as_array().into_iter().flatten() {
                        if entry["status"]["status"] != "connected" {
                            continue;
                        }
                        let Some(hid) = entry["config"]["id"].as_str() else { continue };
                        let Ok(list) = hub.host_rpc(hid, "session.list", json!({})).await else { continue };
                        let mut orphans: Vec<(bool, String)> = vec![];
                        for s in list.as_array().into_iter().flatten() {
                            let link = &s["bot"];
                            if link["clientId"].as_str() == Some(self.client_id()) && link["botId"].as_str() == Some(id) {
                                if let Some(sid) = s["id"].as_str() {
                                    orphans.push((link["role"].as_str() == Some("bot"), sid.to_string()));
                                }
                            }
                        }
                        orphans.sort_by_key(|(is_bot, _)| *is_bot);
                        for (_, sid) in orphans {
                            if deleted.insert((hid.to_string(), sid.clone())) {
                                let _ = hub.host_rpc(hid, "session.delete", json!({"sessionId": sid})).await;
                            }
                        }
                    }
                }
            }
        } else if let Some(sr) = &b.session {
            // Keep the session as an ordinary one when explicitly requested
            let _ = self.rpc(&sr.host, "session.setClientMcp", json!({"sessionId": sr.session_id, "clientMcp": []})).await;
            let _ = self.rpc(&sr.host, "session.setBot", json!({"sessionId": sr.session_id, "bot": null})).await;
        }

        self.store.delete_bot(id)?;
        self.bots.lock().unwrap().remove(id);
        Ok(kept_worktrees)
    }

    /// Remove sessions on `host` owned by this desktop app whose Bot no longer exists (e.g. the host was offline when
    /// the Bot was deleted, or an earlier version left task sessions behind).
    pub(super) async fn prune_deleted_bot_sessions(&self, host: &str) {
        let Ok(hub) = self.hub() else { return };
        if !hub.connected(host) {
            return;
        }
        let Ok(bots) = self.store.bots() else { return };
        let known: HashSet<String> = bots.into_iter().map(|b| b.config.id).collect();
        let Ok(list) = hub.host_rpc(host, "session.list", json!({})).await else { return };
        let mut orphans: Vec<(bool, String)> = vec![];
        for s in list.as_array().into_iter().flatten() {
            let link = &s["bot"];
            if link["clientId"].as_str() != Some(self.client_id()) {
                continue;
            }
            let Some(bid) = link["botId"].as_str().filter(|b| !b.is_empty()) else { continue };
            if !known.contains(bid) && self.store.bot(bid).is_err() {
                if let Some(sid) = s["id"].as_str() {
                    orphans.push((link["role"].as_str() == Some("bot"), sid.to_string()));
                }
            }
        }
        orphans.sort_by_key(|(is_bot, _)| *is_bot);
        for (_, sid) in orphans {
            let _ = hub.host_rpc(host, "session.delete", json!({"sessionId": sid})).await;
        }
    }
}
