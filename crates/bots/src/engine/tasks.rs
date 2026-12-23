use super::helpers::{
    adopted_user_session_id, brief, classify_ended_task_cleanup, has_bot_created_session,
    has_bot_created_worktree, has_uncleaned_prior_sessions, is_desktop_unavailable,
    is_not_git_repo, is_session_not_found, now_ms, phase1_handoff_text, task_uses_browser,
    task_uses_computer, truncate, TaskCleanupClass,
};
use super::{Engine, ENGINE_ORIGIN};
use crate::config::BotConfig;
use crate::prompt;
use crate::store::{
    DeleteTaskRecordResult, EventRow, TaskRow, TaskState, TASK_DELETABLE_STALE_INTERACTION_KINDS,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use yi_proto::{error_codes, AppError};

pub(super) const MAX_CLEANUP_BATCH: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorktreeCleanupStatus {
    None,
    Removed,
    AlreadyGone,
    KeptDirty,
    KeptUnmerged,
    KeptAdopted,
    AbortedNotTerminal,
    Error,
}

#[derive(Debug, Clone)]
pub(super) struct WorktreeCleanupResult {
    pub status: WorktreeCleanupStatus,
    pub path: Option<String>,
    pub branch: Option<String>,
    pub reason: Option<&'static str>,
    pub error: Option<String>,
    pub metadata_updated: bool,
}

impl WorktreeCleanupResult {
    fn none() -> Self {
        Self {
            status: WorktreeCleanupStatus::None,
            path: None,
            branch: None,
            reason: None,
            error: None,
            metadata_updated: false,
        }
    }

    fn kept_adopted() -> Self {
        Self {
            status: WorktreeCleanupStatus::KeptAdopted,
            path: None,
            branch: None,
            reason: None,
            error: None,
            metadata_updated: false,
        }
    }
}

#[derive(Debug, Clone)]
enum RepoBranchLookup {
    Loaded {
        default_branch: String,
        branches: HashMap<String, bool>,
    },
    NoDefaultBranch,
    Failed(String),
}

#[derive(Debug, Default)]
pub(super) struct RepoBranchCache {
    repos: HashMap<String, RepoBranchLookup>,
}

enum WorktreeFlagPatch {
    Dirty,
    Unmerged,
    Error(String),
}

#[derive(Debug, Default)]
pub(super) struct SessionCleanupOutcome {
    pub sessions_deleted: u32,
    pub sessions_unbound: u32,
    pub mutated: bool,
    pub aborted_not_terminal: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RecordDeleteConflict {
    NotTerminal(Option<TaskState>),
    PendingInteraction,
    NotFound,
}

impl RecordDeleteConflict {
    pub(super) fn into_app_error(self, task_id: &str) -> AppError {
        match self {
            RecordDeleteConflict::NotTerminal(_) => AppError::coded(
                error_codes::CONFLICT,
                "bots.taskStillActive",
                "Only completed, failed, or stopped tasks can be cleaned up",
            ),
            RecordDeleteConflict::PendingInteraction => AppError::coded(
                error_codes::CONFLICT,
                "bots.taskHasPendingInteraction",
                "This task still has a pending confirmation; resolve it before deleting the task record",
            ),
            RecordDeleteConflict::NotFound => AppError::coded(
                error_codes::NOT_FOUND,
                "bots.taskNotFound",
                format!("Task not found: {task_id}"),
            )
            .param("id", task_id),
        }
    }
}

#[derive(Debug)]
pub(super) struct SingleTaskCleanupOutcome {
    pub task_id: String,
    pub title: String,
    pub cleaned: bool,
    pub already_clean: bool,
    pub record_deleted: bool,
    pub sessions_deleted: u32,
    pub sessions_unbound: u32,
    pub worktree: WorktreeCleanupResult,
    pub mutated: bool,
    pub error: Option<String>,
    pub record_delete_conflict: Option<RecordDeleteConflict>,
}

fn app_err_key(e: &anyhow::Error) -> Option<&str> {
    e.chain()
        .find_map(|cause| cause.downcast_ref::<AppError>().and_then(AppError::key))
}

fn is_worktree_gone_error(e: &anyhow::Error) -> bool {
    if matches!(
        app_err_key(e),
        Some("git.worktreeNotFound" | "git.notRepo" | "git.worktreeRootNotFound")
    ) {
        return true;
    }
    is_not_git_repo(e)
}

pub(super) fn parse_task_ids_param(a: &Value, key: &str) -> Result<Option<Vec<String>>> {
    let Some(val) = a.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array() else {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "bots.taskIdsMustBeArray",
            format!("Parameter `{key}` must be an array of task IDs"),
        )
        .param("param", key)
        .into());
    };
    if arr.len() > MAX_CLEANUP_BATCH {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "bots.taskIdsTooMany",
            format!("Parameter `{key}` accepts at most {MAX_CLEANUP_BATCH} task IDs"),
        )
        .param("param", key)
        .param("max", MAX_CLEANUP_BATCH as u64)
        .into());
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.taskIdElementInvalid",
                format!("Every element of `{key}` must be a non-empty string"),
            )
            .param("param", key)
            .into());
        };
        if seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
    Ok(Some(out))
}

fn collect_pending_task_sessions(t: &TaskRow) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(sid) = t
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if seen.insert(sid.to_string()) {
            out.push(sid.to_string());
        }
    }
    let legacy_priors_cleaned = t.cleaned_at.is_some() && t.session_id.is_none();
    if !legacy_priors_cleaned {
        if let Some(priors) = t.spec["priorSessions"].as_array() {
            for p in priors {
                if p["cleaned"].as_bool() == Some(true) {
                    continue;
                }
                if let Some(psid) = p["sessionId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if seen.insert(psid.to_string()) {
                        out.push(psid.to_string());
                    }
                }
            }
        }
    }
    out
}

fn mark_prior_sessions_cleaned(spec: &mut Value) {
    if let Some(priors) = spec.get_mut("priorSessions").and_then(Value::as_array_mut) {
        for p in priors {
            if let Some(obj) = p.as_object_mut() {
                let has_sid = obj
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if has_sid {
                    obj.insert("cleaned".into(), json!(true));
                }
            }
        }
    }
}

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
            self.push_bot_bindings_updated(&t.bot_id);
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
        let connectors = self.connector_summaries_for(c, true);
        let branch = worktree.as_ref().and_then(|w| w["branch"].as_str());
        let env = prompt::TaskEnv {
            mode: &mode,
            cwd: &cwd,
            workspace: &t.workspace,
            branch,
            sop,
            memories: &memories,
            connectors: &connectors,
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

        self.push_bot_bindings_updated(&c.id);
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
        let connectors = self.connector_summaries_for(c, true);
        let env = prompt::TaskEnv {
            mode: "worktree",
            cwd: &wt_path,
            workspace: &t.workspace,
            branch: branch.as_deref(),
            sop,
            memories: &memories,
            connectors: &connectors,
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
        self.push_bot_bindings_updated(&t.bot_id);
        self.start_queued(&t.bot_id).await;
        self.changed();
        Ok(())
    }

    async fn lookup_repo_branches(
        &self,
        repo_key: &str,
        branch_cache: Option<&mut RepoBranchCache>,
    ) -> RepoBranchLookup {
        if let Some(cache) = branch_cache.as_deref() {
            if let Some(hit) = cache.repos.get(repo_key) {
                return hit.clone();
            }
        }
        let lookup = match self
            .rpc(
                "git.branches",
                json!({ "cwd": repo_key, "includeRemote": false }),
            )
            .await
        {
            Err(e) => RepoBranchLookup::Failed(format!("{e:#}")),
            Ok(bv) => match bv.get("branches").and_then(Value::as_array) {
                None => RepoBranchLookup::Failed(
                    "git.branches response missing branches array".into(),
                ),
                Some(arr) => match bv["defaultBranch"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    None => RepoBranchLookup::NoDefaultBranch,
                    Some(def) => {
                        let mut branches = HashMap::with_capacity(arr.len());
                        for item in arr {
                            if let Some(name) = item["name"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                branches.insert(
                                    name.to_string(),
                                    item["merged"].as_bool() == Some(true),
                                );
                            }
                        }
                        RepoBranchLookup::Loaded {
                            default_branch: def.to_string(),
                            branches,
                        }
                    }
                },
            },
        };
        if let Some(cache) = branch_cache {
            cache.repos.insert(repo_key.to_string(), lookup.clone());
        }
        lookup
    }

    pub(super) fn is_task_in_flight(&self, task_id: &str) -> bool {
        if self.starting_tasks.lock().unwrap().contains_key(task_id) {
            return true;
        }
        self.task_busy
            .lock()
            .unwrap()
            .get(task_id)
            .copied()
            .unwrap_or(false)
    }

    fn preflight_terminal_worktree(&self, t: &TaskRow, expected_path: &str) -> bool {
        if self.is_task_in_flight(&t.id) {
            return false;
        }
        let Ok(latest) = self.store.task(&t.id) else {
            return false;
        };
        latest.state.is_terminal()
            && latest
                .worktree
                .as_ref()
                .and_then(|w| w["path"].as_str())
                .map(str::trim)
                == Some(expected_path)
            && latest.session_id == t.session_id
    }

    fn cas_mark_worktree_flag(
        &self,
        t: &mut TaskRow,
        expected_path: &str,
        require_terminal: bool,
        patch: WorktreeFlagPatch,
    ) -> bool {
        let Ok(Some(updated_wt)) = self.store.update_task(&t.id, |fresh| {
            if require_terminal && !fresh.state.is_terminal() {
                return Ok(None);
            }
            let Some(w) = fresh.worktree.as_mut().and_then(Value::as_object_mut) else {
                return Ok(None);
            };
            if w.get("path").and_then(Value::as_str).map(str::trim) != Some(expected_path) {
                return Ok(None);
            }
            let before = w.clone();
            match &patch {
                WorktreeFlagPatch::Dirty => {
                    w.insert("dirty".into(), json!(true));
                    w.remove("unmerged");
                    w.remove("error");
                }
                WorktreeFlagPatch::Unmerged => {
                    w.insert("unmerged".into(), json!(true));
                    w.remove("dirty");
                    w.remove("error");
                }
                WorktreeFlagPatch::Error(msg) => {
                    w.insert("error".into(), json!(truncate(msg, 200)));
                }
            }
            if *w == before {
                return Ok(None);
            }
            Ok(Some(fresh.worktree.clone()))
        }) else {
            return false;
        };
        t.worktree = updated_wt;
        true
    }

    fn cas_clear_worktree(&self, t: &mut TaskRow, expected_path: &str, require_terminal: bool) -> bool {
        let Ok(Some(())) = self.store.update_task(&t.id, |fresh| {
            if require_terminal && !fresh.state.is_terminal() {
                return Ok(None);
            }
            if fresh
                .worktree
                .as_ref()
                .and_then(|w| w["path"].as_str())
                .map(str::trim)
                != Some(expected_path)
            {
                return Ok(None);
            }
            fresh.worktree = None;
            Ok(Some(()))
        }) else {
            return false;
        };
        t.worktree = None;
        true
    }

    pub(super) async fn drop_worktree_safe(
        &self,
        t: &mut TaskRow,
        keep_unmerged: bool,
        require_terminal: bool,
        dry_run: bool,
        branch_cache: Option<&mut RepoBranchCache>,
    ) -> WorktreeCleanupResult {
        // 1. Extract worktree path
        let Some(path) = t
            .worktree
            .as_ref()
            .and_then(|w| w["path"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return WorktreeCleanupResult::none();
        };
        let stored_branch = t
            .worktree
            .as_ref()
            .and_then(|w| w["branch"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // 2. Check uncommitted changes and directory existence (100% fail-closed)
        let changes_val = match self
            .rpc("git.changes", json!({ "cwd": path, "diff": false }))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                let err = format!("{e:#}");
                let metadata_updated = if !dry_run {
                    self.cas_mark_worktree_flag(
                        t,
                        &path,
                        require_terminal,
                        WorktreeFlagPatch::Error(err.clone()),
                    )
                } else {
                    false
                };
                return WorktreeCleanupResult {
                    status: WorktreeCleanupStatus::Error,
                    path: Some(path),
                    branch: stored_branch,
                    reason: Some("error"),
                    error: Some(err),
                    metadata_updated,
                };
            }
        };

        // Case A: directory missing or no longer a git repository (`repo: null`)
        if changes_val.get("repo").is_some_and(Value::is_null) {
            if dry_run {
                return WorktreeCleanupResult {
                    status: WorktreeCleanupStatus::AlreadyGone,
                    path: Some(path),
                    branch: stored_branch,
                    reason: None,
                    error: None,
                    metadata_updated: false,
                };
            }
            if require_terminal && !self.preflight_terminal_worktree(t, &path) {
                return WorktreeCleanupResult {
                    status: WorktreeCleanupStatus::AbortedNotTerminal,
                    path: Some(path),
                    branch: stored_branch,
                    reason: None,
                    error: None,
                    metadata_updated: false,
                };
            }
            let repo_cwd = t
                .worktree
                .as_ref()
                .and_then(|w| w["repo"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let ws = t.workspace.trim();
                    (!ws.is_empty()).then_some(ws)
                })
                .map(str::to_string);
            if let Some(repo) = repo_cwd {
                if let Err(e) = self
                    .rpc("git.worktreeRemove", json!({ "cwd": repo, "path": path }))
                    .await
                {
                    if !is_worktree_gone_error(&e) {
                        let err = format!("{e:#}");
                        let metadata_updated = self.cas_mark_worktree_flag(
                            t,
                            &path,
                            require_terminal,
                            WorktreeFlagPatch::Error(err.clone()),
                        );
                        return WorktreeCleanupResult {
                            status: WorktreeCleanupStatus::Error,
                            path: Some(path),
                            branch: stored_branch,
                            reason: Some("error"),
                            error: Some(err),
                            metadata_updated,
                        };
                    }
                }
            }
            let cleared = self.cas_clear_worktree(t, &path, require_terminal);
            if !cleared && require_terminal {
                return WorktreeCleanupResult {
                    status: WorktreeCleanupStatus::AbortedNotTerminal,
                    path: Some(path),
                    branch: stored_branch,
                    reason: None,
                    error: None,
                    metadata_updated: false,
                };
            }
            return WorktreeCleanupResult {
                status: WorktreeCleanupStatus::AlreadyGone,
                path: Some(path),
                branch: stored_branch,
                reason: None,
                error: None,
                metadata_updated: cleared,
            };
        }

        // Case D: malformed `git.changes` response (missing `files` array) -> fail-closed
        let Some(files) = changes_val.get("files").and_then(Value::as_array) else {
            let err = "git.changes response missing files array".to_string();
            let metadata_updated = if !dry_run {
                self.cas_mark_worktree_flag(
                    t,
                    &path,
                    require_terminal,
                    WorktreeFlagPatch::Error(err.clone()),
                )
            } else {
                false
            };
            return WorktreeCleanupResult {
                status: WorktreeCleanupStatus::Error,
                path: Some(path),
                branch: stored_branch,
                reason: Some("error"),
                error: Some(err),
                metadata_updated,
            };
        };

        let live_branch = changes_val["branch"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| stored_branch.clone());

        // Case C: dirty worktree (modified or untracked files)
        if !files.is_empty() {
            let metadata_updated = if !dry_run {
                self.cas_mark_worktree_flag(
                    t,
                    &path,
                    require_terminal,
                    WorktreeFlagPatch::Dirty,
                )
            } else {
                false
            };
            return WorktreeCleanupResult {
                status: WorktreeCleanupStatus::KeptDirty,
                path: Some(path),
                branch: live_branch,
                reason: Some("dirty"),
                error: None,
                metadata_updated,
            };
        }

        // 3. 100% Fail-Closed unmerged commit check
        if keep_unmerged {
            let Some(branch) = live_branch
                .as_deref()
                .filter(|b| !b.is_empty() && *b != "HEAD")
            else {
                let metadata_updated = if !dry_run {
                    self.cas_mark_worktree_flag(
                        t,
                        &path,
                        require_terminal,
                        WorktreeFlagPatch::Unmerged,
                    )
                } else {
                    false
                };
                return WorktreeCleanupResult {
                    status: WorktreeCleanupStatus::KeptUnmerged,
                    path: Some(path),
                    branch: live_branch,
                    reason: Some("unmerged"),
                    error: None,
                    metadata_updated,
                };
            };

            let repo_key = t
                .worktree
                .as_ref()
                .and_then(|w| w["repo"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let ws = t.workspace.trim();
                    (!ws.is_empty()).then_some(ws)
                })
                .unwrap_or(path.as_str())
                .to_string();

            match self.lookup_repo_branches(&repo_key, branch_cache).await {
                RepoBranchLookup::Failed(err) => {
                    let metadata_updated = if !dry_run {
                        self.cas_mark_worktree_flag(
                            t,
                            &path,
                            require_terminal,
                            WorktreeFlagPatch::Error(err.clone()),
                        )
                    } else {
                        false
                    };
                    return WorktreeCleanupResult {
                        status: WorktreeCleanupStatus::Error,
                        path: Some(path),
                        branch: live_branch,
                        reason: Some("error"),
                        error: Some(err),
                        metadata_updated,
                    };
                }
                RepoBranchLookup::NoDefaultBranch => {
                    let metadata_updated = if !dry_run {
                        self.cas_mark_worktree_flag(
                            t,
                            &path,
                            require_terminal,
                            WorktreeFlagPatch::Unmerged,
                        )
                    } else {
                        false
                    };
                    return WorktreeCleanupResult {
                        status: WorktreeCleanupStatus::KeptUnmerged,
                        path: Some(path),
                        branch: live_branch,
                        reason: Some("unmerged"),
                        error: None,
                        metadata_updated,
                    };
                }
                RepoBranchLookup::Loaded {
                    default_branch,
                    branches,
                } => {
                    let is_merged = branch != default_branch
                        && branches.get(branch).copied() == Some(true);
                    if !is_merged {
                        let metadata_updated = if !dry_run {
                            self.cas_mark_worktree_flag(
                                t,
                                &path,
                                require_terminal,
                                WorktreeFlagPatch::Unmerged,
                            )
                        } else {
                            false
                        };
                        return WorktreeCleanupResult {
                            status: WorktreeCleanupStatus::KeptUnmerged,
                            path: Some(path),
                            branch: live_branch,
                            reason: Some("unmerged"),
                            error: None,
                            metadata_updated,
                        };
                    }
                }
            }
        }

        // 4. Preflight TOCTOU re-check + safe removal
        if dry_run {
            return WorktreeCleanupResult {
                status: WorktreeCleanupStatus::Removed,
                path: Some(path),
                branch: live_branch,
                reason: None,
                error: None,
                metadata_updated: false,
            };
        }

        if require_terminal && !self.preflight_terminal_worktree(t, &path) {
            return WorktreeCleanupResult {
                status: WorktreeCleanupStatus::AbortedNotTerminal,
                path: Some(path),
                branch: live_branch,
                reason: None,
                error: None,
                metadata_updated: false,
            };
        }

        if let Some(sid) = t.session_id.as_deref() {
            let adopted_sid = adopted_user_session_id(t).map(str::to_string);
            let bot_main_sid = self
                .store
                .bot(&t.bot_id)
                .ok()
                .and_then(|b| b.session.map(|s| s.session_id));
            let protected_sids = self
                .store
                .non_terminal_session_ids_excluding(if require_terminal {
                    None
                } else {
                    Some(&t.id)
                })
                .unwrap_or_default();
            if adopted_sid.as_deref() != Some(sid)
                && bot_main_sid.as_deref() != Some(sid)
                && !protected_sids.contains(sid)
            {
                let _ = self.rpc("session.kill", json!({ "sessionId": sid })).await;
            }
        }

        match self.rpc("git.worktreeRemove", json!({ "path": path })).await {
            Ok(_) => {
                let cleared = self.cas_clear_worktree(t, &path, require_terminal);
                WorktreeCleanupResult {
                    status: WorktreeCleanupStatus::Removed,
                    path: Some(path),
                    branch: live_branch,
                    reason: None,
                    error: None,
                    metadata_updated: cleared,
                }
            }
            Err(e) => {
                let err = format!("{e:#}");
                let metadata_updated = self.cas_mark_worktree_flag(
                    t,
                    &path,
                    require_terminal,
                    WorktreeFlagPatch::Error(err.clone()),
                );
                WorktreeCleanupResult {
                    status: WorktreeCleanupStatus::Error,
                    path: Some(path),
                    branch: live_branch,
                    reason: Some("error"),
                    error: Some(err),
                    metadata_updated,
                }
            }
        }
    }

    pub(super) async fn clean_task_sessions_cas(
        &self,
        t: &mut TaskRow,
        dry_run: bool,
    ) -> Result<SessionCleanupOutcome> {
        let mut out = SessionCleanupOutcome::default();
        let expected_sid = t.session_id.clone();
        let pending_sids = collect_pending_task_sessions(t);
        if pending_sids.is_empty() {
            if !dry_run && t.cleaned_at.is_none() {
                let now = now_ms();
                if self
                    .store
                    .update_task(&t.id, |fresh| {
                        if !fresh.state.is_terminal() || fresh.session_id.is_some() {
                            return Ok(None);
                        }
                        fresh.cleaned_at = Some(now);
                        if !has_bot_created_worktree(fresh) && fresh.worktree.is_some() {
                            fresh.worktree = None;
                        }
                        Ok(Some(fresh.clone()))
                    })?
                    .is_some()
                {
                    t.cleaned_at = Some(now);
                    if !has_bot_created_worktree(t) && t.worktree.is_some() {
                        t.worktree = None;
                    }
                    out.mutated = true;
                }
            }
            return Ok(out);
        }

        let adopted_sid = adopted_user_session_id(t).map(str::to_string);
        let bot_main_sid = self
            .store
            .bot(&t.bot_id)
            .ok()
            .and_then(|b| b.session.map(|s| s.session_id));
        let protected_sids = self.store.non_terminal_session_ids()?;

        if dry_run {
            for sid in &pending_sids {
                if bot_main_sid.as_deref() == Some(sid.as_str())
                    || protected_sids.contains(sid.as_str())
                {
                    continue;
                }
                if adopted_sid.as_deref() == Some(sid.as_str()) {
                    out.sessions_unbound += 1;
                } else {
                    out.sessions_deleted += 1;
                }
            }
            return Ok(out);
        }

        // Preflight TOCTOU check before deleting or unbinding sessions
        if self.is_task_in_flight(&t.id) {
            out.aborted_not_terminal = true;
            return Ok(out);
        }
        let latest = self.store.task(&t.id)?;
        if !latest.state.is_terminal() || latest.session_id != expected_sid {
            out.aborted_not_terminal = true;
            return Ok(out);
        }

        let mut first_err: Option<String> = None;
        for sid in &pending_sids {
            if bot_main_sid.as_deref() == Some(sid.as_str())
                || protected_sids.contains(sid.as_str())
            {
                continue;
            }
            if adopted_sid.as_deref() == Some(sid.as_str()) {
                match self
                    .rpc("session.setBot", json!({ "sessionId": sid, "bot": Value::Null }))
                    .await
                {
                    Ok(_) => out.sessions_unbound += 1,
                    Err(e) if is_session_not_found(&e) => {}
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{e:#}"));
                        }
                    }
                }
            } else {
                match self
                    .rpc("session.delete", json!({ "sessionId": sid }))
                    .await
                {
                    Ok(_) => out.sessions_deleted += 1,
                    Err(e) if is_session_not_found(&e) => {}
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{e:#}"));
                        }
                    }
                }
            }
        }

        if let Some(err) = first_err {
            out.error = Some(err);
            out.mutated = out.sessions_deleted > 0 || out.sessions_unbound > 0;
            return Ok(out);
        }

        let now = now_ms();
        let updated = self.store.update_task(&t.id, |fresh| {
            if !fresh.state.is_terminal() || fresh.session_id != expected_sid {
                return Ok(None);
            }
            fresh.session_id = None;
            fresh.cleaned_at = Some(now);
            mark_prior_sessions_cleaned(&mut fresh.spec);
            if !has_bot_created_worktree(fresh) && fresh.worktree.is_some() {
                fresh.worktree = None;
            }
            Ok(Some(fresh.clone()))
        })?;
        match updated {
            Some(fresh) => {
                *t = fresh;
                self.task_busy.lock().unwrap().remove(&t.id);
                out.mutated = true;
            }
            None => {
                out.aborted_not_terminal = true;
            }
        }
        Ok(out)
    }

    fn finalize_delete_task_record(
        &self,
        t: &TaskRow,
        outcome: &mut SingleTaskCleanupOutcome,
    ) -> Result<()> {
        if self.is_task_in_flight(&t.id) {
            let latest_state = self
                .store
                .task(&t.id)
                .ok()
                .filter(|row| row.bot_id == t.bot_id)
                .map(|row| row.state);
            outcome.record_deleted = false;
            outcome.record_delete_conflict = Some(RecordDeleteConflict::NotTerminal(latest_state));
            return Ok(());
        }
        match self.store.delete_ended_task_atomic(&t.bot_id, &t.id)? {
            DeleteTaskRecordResult::Deleted => {
                self.task_busy.lock().unwrap().remove(&t.id);
                outcome.record_deleted = true;
                outcome.cleaned = true;
                outcome.already_clean = false;
                outcome.mutated = true;
            }
            DeleteTaskRecordResult::NotFound => {
                self.task_busy.lock().unwrap().remove(&t.id);
                outcome.record_deleted = false;
                outcome.record_delete_conflict = Some(RecordDeleteConflict::NotFound);
            }
            DeleteTaskRecordResult::NotTerminal(st) => {
                outcome.record_deleted = false;
                outcome.record_delete_conflict = Some(RecordDeleteConflict::NotTerminal(Some(st)));
            }
            DeleteTaskRecordResult::HasPendingInteraction => {
                outcome.record_deleted = false;
                outcome.record_delete_conflict = Some(RecordDeleteConflict::PendingInteraction);
            }
            DeleteTaskRecordResult::HasUncleanedSessions => {
                outcome.record_deleted = false;
                outcome.error =
                    Some("Task still has uncleaned sessions; record preserved".into());
            }
            DeleteTaskRecordResult::HasKeptWorktree => {
                outcome.record_deleted = false;
                outcome.error = Some("Task still has a worktree; record preserved".into());
            }
        }
        Ok(())
    }

    /// Single source of truth for cleaning up (and optionally permanently deleting) one ended task
    /// (shared by `tasks.cleanup`, `tasks.delete`, `tasks.cleanupEnded`, and `yi_bot.cleanup_tasks`).
    /// Never calls `self.changed()`.
    pub(super) async fn cleanup_single_ended_task(
        &self,
        tid: &str,
        expected_bot_id: Option<&str>,
        branch_cache: Option<&mut RepoBranchCache>,
        delete_record: bool,
        dry_run: bool,
        actor: &str,
    ) -> Result<SingleTaskCleanupOutcome> {
        let mut t = self.store.task(tid)?;
        if expected_bot_id.is_some_and(|bid| t.bot_id != bid) {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "bots.taskNotFound",
                format!("Task not found: {tid}"),
            )
            .param("id", tid)
            .into());
        }
        if !t.state.is_terminal() {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.taskStillActive",
                "Only completed, failed, or stopped tasks can be cleaned up",
            )
            .into());
        }
        if !dry_run && self.is_task_in_flight(&t.id) {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.taskStillActive",
                "Only completed, failed, or stopped tasks can be cleaned up",
            )
            .into());
        }
        if delete_record {
            let has_blocking_pending = self
                .store
                .pending_interactions_for_task(&t.id, None)?
                .iter()
                .any(|inter| !TASK_DELETABLE_STALE_INTERACTION_KINDS.contains(&inter.kind.as_str()));
            if has_blocking_pending {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "bots.taskHasPendingInteraction",
                    "This task still has a pending confirmation; resolve it before deleting the task record",
                )
                .into());
            }
        }

        let class = classify_ended_task_cleanup(&t);
        if class == TaskCleanupClass::Clean {
            if delete_record {
                if dry_run {
                    return Ok(SingleTaskCleanupOutcome {
                        task_id: t.id,
                        title: t.title,
                        cleaned: true,
                        already_clean: false,
                        record_deleted: true,
                        sessions_deleted: 0,
                        sessions_unbound: 0,
                        worktree: WorktreeCleanupResult::none(),
                        mutated: false,
                        error: None,
                        record_delete_conflict: None,
                    });
                }
                let settled = self
                    .settle_task_interactions(
                        &t.id,
                        TASK_DELETABLE_STALE_INTERACTION_KINDS,
                        "superseded",
                        actor,
                        "Task record deleted",
                        Some("Task record deleted"),
                    )
                    .await;
                let mut outcome = SingleTaskCleanupOutcome {
                    task_id: t.id.clone(),
                    title: t.title.clone(),
                    cleaned: false,
                    already_clean: false,
                    record_deleted: false,
                    sessions_deleted: 0,
                    sessions_unbound: 0,
                    worktree: WorktreeCleanupResult::none(),
                    mutated: settled > 0,
                    error: None,
                    record_delete_conflict: None,
                };
                self.finalize_delete_task_record(&t, &mut outcome)?;
                return Ok(outcome);
            }

            let mut mutated = false;
            if !dry_run && t.cleaned_at.is_none() {
                let now = now_ms();
                if self
                    .store
                    .update_task(&t.id, |fresh| {
                        if !fresh.state.is_terminal()
                            || fresh.session_id.is_some()
                            || fresh.worktree.is_some()
                            || fresh.cleaned_at.is_some()
                        {
                            return Ok(None);
                        }
                        fresh.cleaned_at = Some(now);
                        Ok(Some(()))
                    })?
                    .is_some()
                {
                    mutated = true;
                }
            }
            return Ok(SingleTaskCleanupOutcome {
                task_id: t.id,
                title: t.title,
                cleaned: false,
                already_clean: true,
                record_deleted: false,
                sessions_deleted: 0,
                sessions_unbound: 0,
                worktree: WorktreeCleanupResult::none(),
                mutated,
                error: None,
                record_delete_conflict: None,
            });
        }

        let is_adopted = t.spec["adopted"].as_bool() == Some(true);
        let bot_wt = has_bot_created_worktree(&t);
        let bot_sess = has_bot_created_session(&t);

        // Branch A: pure adopted task (unbind user session(s) and clear references only; never delete)
        if is_adopted && !bot_wt && !bot_sess {
            let had_wt = t.worktree.is_some();
            let expected_sid = t.session_id.clone();
            let pending_sids = collect_pending_task_sessions(&t);
            let bot_main_sid = self
                .store
                .bot(&t.bot_id)
                .ok()
                .and_then(|b| b.session.map(|s| s.session_id));
            let protected_sids = self.store.non_terminal_session_ids()?;
            let unbindable: Vec<String> = pending_sids
                .into_iter()
                .filter(|sid| {
                    bot_main_sid.as_deref() != Some(sid.as_str())
                        && !protected_sids.contains(sid.as_str())
                })
                .collect();

            let wt_outcome = if had_wt {
                WorktreeCleanupResult::kept_adopted()
            } else {
                WorktreeCleanupResult::none()
            };

            if dry_run {
                return Ok(SingleTaskCleanupOutcome {
                    task_id: t.id,
                    title: t.title,
                    cleaned: true,
                    already_clean: false,
                    record_deleted: delete_record,
                    sessions_deleted: 0,
                    sessions_unbound: unbindable.len() as u32,
                    worktree: wt_outcome,
                    mutated: false,
                    error: None,
                    record_delete_conflict: None,
                });
            }

            if self.is_task_in_flight(&t.id) {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "bots.taskStillActive",
                    "Only completed, failed, or stopped tasks can be cleaned up",
                )
                .into());
            }
            let latest = self.store.task(&t.id)?;
            if !latest.state.is_terminal() || latest.session_id != expected_sid {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "bots.taskStillActive",
                    "Only completed, failed, or stopped tasks can be cleaned up",
                )
                .into());
            }

            let mut sessions_unbound = 0u32;
            let mut first_err: Option<String> = None;
            for sid in &unbindable {
                match self
                    .rpc("session.setBot", json!({ "sessionId": sid, "bot": Value::Null }))
                    .await
                {
                    Ok(_) => sessions_unbound += 1,
                    Err(e) if is_session_not_found(&e) => {}
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{e:#}"));
                        }
                    }
                }
            }
            if let Some(err) = first_err {
                return Ok(SingleTaskCleanupOutcome {
                    task_id: t.id,
                    title: t.title,
                    cleaned: false,
                    already_clean: false,
                    record_deleted: false,
                    sessions_deleted: 0,
                    sessions_unbound,
                    worktree: wt_outcome,
                    mutated: sessions_unbound > 0,
                    error: Some(err),
                    record_delete_conflict: None,
                });
            }

            // Settle stale lifecycle cards before clearing session_id/worktree so surviving
            // adopted user sessions receive settled receipts with full task metadata.
            let mut settled = 0usize;
            if delete_record {
                settled += self
                    .settle_task_interactions(
                        &t.id,
                        TASK_DELETABLE_STALE_INTERACTION_KINDS,
                        "superseded",
                        actor,
                        "Task record deleted",
                        Some("Task record deleted"),
                    )
                    .await;
            }

            let now = now_ms();
            let updated = self.store.update_task(&t.id, |fresh| {
                if !fresh.state.is_terminal() || fresh.session_id != expected_sid {
                    return Ok(None);
                }
                fresh.session_id = None;
                fresh.worktree = None;
                fresh.cleaned_at = Some(now);
                mark_prior_sessions_cleaned(&mut fresh.spec);
                Ok(Some(fresh.clone()))
            })?;
            let Some(fresh) = updated else {
                let latest_state = self
                    .store
                    .task(&t.id)
                    .ok()
                    .filter(|row| row.bot_id == t.bot_id)
                    .map(|row| row.state);
                return Ok(SingleTaskCleanupOutcome {
                    task_id: t.id,
                    title: t.title,
                    cleaned: false,
                    already_clean: false,
                    record_deleted: false,
                    sessions_deleted: 0,
                    sessions_unbound,
                    worktree: wt_outcome,
                    mutated: sessions_unbound > 0 || settled > 0,
                    error: None,
                    record_delete_conflict: Some(RecordDeleteConflict::NotTerminal(latest_state)),
                });
            };
            t = fresh;
            self.task_busy.lock().unwrap().remove(&t.id);
            let mut outcome = SingleTaskCleanupOutcome {
                task_id: t.id.clone(),
                title: t.title.clone(),
                cleaned: true,
                already_clean: false,
                record_deleted: false,
                sessions_deleted: 0,
                sessions_unbound,
                worktree: wt_outcome,
                mutated: true,
                error: None,
                record_delete_conflict: None,
            };
            if delete_record {
                // Re-sweep in case a stale lifecycle interaction arrived in the narrow window.
                let _ = self
                    .settle_task_interactions(
                        &t.id,
                        TASK_DELETABLE_STALE_INTERACTION_KINDS,
                        "superseded",
                        actor,
                        "Task record deleted",
                        Some("Task record deleted"),
                    )
                    .await;
                self.finalize_delete_task_record(&t, &mut outcome)?;
            }
            return Ok(outcome);
        }

        // Branch B: regular Bot task or adopted task upgraded with a Bot worktree/session
        let had_sessions = t.session_id.is_some() || has_uncleaned_prior_sessions(&t);

        // Step B1: safe Bot worktree removal / fail-closed retention
        let wt_res = if bot_wt {
            self.drop_worktree_safe(&mut t, true, true, dry_run, branch_cache)
                .await
        } else {
            WorktreeCleanupResult::none()
        };
        if wt_res.status == WorktreeCleanupStatus::AbortedNotTerminal {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.taskStillActive",
                "Only completed, failed, or stopped tasks can be cleaned up",
            )
            .into());
        }

        // Step B2: session cleanup with atomic CAS
        let sess_res = if had_sessions {
            let r = self.clean_task_sessions_cas(&mut t, dry_run).await?;
            if r.aborted_not_terminal {
                let wt_mutated = wt_res.metadata_updated
                    || matches!(
                        wt_res.status,
                        WorktreeCleanupStatus::Removed | WorktreeCleanupStatus::AlreadyGone
                    );
                let latest_state = self
                    .store
                    .task(&t.id)
                    .ok()
                    .filter(|row| row.bot_id == t.bot_id)
                    .map(|row| row.state);
                return Ok(SingleTaskCleanupOutcome {
                    task_id: t.id,
                    title: t.title,
                    cleaned: false,
                    already_clean: false,
                    record_deleted: false,
                    sessions_deleted: r.sessions_deleted,
                    sessions_unbound: r.sessions_unbound,
                    worktree: wt_res,
                    mutated: wt_mutated || r.mutated,
                    error: None,
                    record_delete_conflict: Some(RecordDeleteConflict::NotTerminal(latest_state)),
                });
            }
            r
        } else {
            let mut r = SessionCleanupOutcome::default();
            if !dry_run && t.worktree.is_none() && t.cleaned_at.is_none() {
                let now = now_ms();
                if self
                    .store
                    .update_task(&t.id, |fresh| {
                        if !fresh.state.is_terminal()
                            || fresh.session_id.is_some()
                            || fresh.worktree.is_some()
                        {
                            return Ok(None);
                        }
                        fresh.cleaned_at = Some(now);
                        Ok(Some(()))
                    })?
                    .is_some()
                {
                    t.cleaned_at = Some(now);
                    r.mutated = true;
                }
            }
            r
        };

        // Step B3: split dry-run prediction from live deletion gate
        let did_clean = sess_res.sessions_deleted > 0
            || sess_res.sessions_unbound > 0
            || matches!(
                wt_res.status,
                WorktreeCleanupStatus::Removed | WorktreeCleanupStatus::AlreadyGone
            )
            || (had_sessions && sess_res.error.is_none());

        if dry_run {
            let would_delete_record = delete_record
                && sess_res.error.is_none()
                && (!bot_wt
                    || matches!(
                        wt_res.status,
                        WorktreeCleanupStatus::None
                            | WorktreeCleanupStatus::Removed
                            | WorktreeCleanupStatus::AlreadyGone
                            | WorktreeCleanupStatus::KeptAdopted
                    ));
            let cleaned = sess_res.error.is_none() && (did_clean || would_delete_record);
            return Ok(SingleTaskCleanupOutcome {
                task_id: t.id,
                title: t.title,
                cleaned,
                already_clean: false,
                record_deleted: would_delete_record,
                sessions_deleted: sess_res.sessions_deleted,
                sessions_unbound: sess_res.sessions_unbound,
                worktree: wt_res,
                mutated: false,
                error: sess_res.error,
                record_delete_conflict: None,
            });
        }

        let wt_mutated = wt_res.metadata_updated
            || matches!(
                wt_res.status,
                WorktreeCleanupStatus::Removed | WorktreeCleanupStatus::AlreadyGone
            );
        let mutated = wt_mutated || sess_res.mutated;
        let cleaned = sess_res.error.is_none() && did_clean;

        let mut outcome = SingleTaskCleanupOutcome {
            task_id: t.id.clone(),
            title: t.title.clone(),
            cleaned,
            already_clean: false,
            record_deleted: false,
            sessions_deleted: sess_res.sessions_deleted,
            sessions_unbound: sess_res.sessions_unbound,
            worktree: wt_res,
            mutated,
            error: sess_res.error,
            record_delete_conflict: None,
        };

        let eligible_to_delete = delete_record
            && outcome.error.is_none()
            && t.session_id.is_none()
            && !t.has_uncleaned_prior_sessions()
            && t.worktree.is_none()
            && !matches!(
                outcome.worktree.status,
                WorktreeCleanupStatus::KeptDirty
                    | WorktreeCleanupStatus::KeptUnmerged
                    | WorktreeCleanupStatus::Error
            );
        if eligible_to_delete {
            let settled = self
                .settle_task_interactions(
                    &t.id,
                    TASK_DELETABLE_STALE_INTERACTION_KINDS,
                    "superseded",
                    actor,
                    "Task record deleted",
                    Some("Task record deleted"),
                )
                .await;
            outcome.mutated |= settled > 0;
            self.finalize_delete_task_record(&t, &mut outcome)?;
        }

        Ok(outcome)
    }

    /// Batch cleanup/delete engine shared by `tasks.cleanupEnded` RPC and `yi_bot.cleanup_tasks` MCP.
    pub(super) async fn cleanup_ended_tasks_batch(
        &self,
        bot_id: &str,
        explicit_task_ids: Option<Vec<String>>,
        include_failed: bool,
        recheck_kept_worktrees: bool,
        delete_records: bool,
        dry_run: bool,
        actor: &str,
    ) -> Result<Value> {
        let _bot = self.store.bot(bot_id)?;
        let _cleaning_guard = if dry_run {
            None
        } else {
            Some(self.try_acquire_cleaning_bot(bot_id)?)
        };

        let (target_ids, remaining) = match explicit_task_ids {
            Some(ids) => (ids, 0usize),
            None => {
                let blocked_ids = if delete_records {
                    self.store.blocking_pending_interaction_task_ids(bot_id)?
                } else {
                    HashSet::new()
                };
                let rows =
                    self.store
                        .ended_tasks_for_bot(bot_id, include_failed, delete_records)?;
                let mut actionable = Vec::new();
                let mut clean_records = Vec::new();
                let mut kept_only = Vec::new();
                for row in rows {
                    if blocked_ids.contains(&row.id) {
                        continue;
                    }
                    match classify_ended_task_cleanup(&row) {
                        TaskCleanupClass::Actionable => actionable.push(row.id),
                        TaskCleanupClass::Clean => {
                            if delete_records {
                                clean_records.push(row.id);
                            }
                        }
                        TaskCleanupClass::KeptWorktreeOnly => kept_only.push(row.id),
                    }
                }
                let mut queue = actionable;
                queue.extend(clean_records);
                if recheck_kept_worktrees {
                    queue.extend(kept_only);
                }
                let rem = queue.len().saturating_sub(MAX_CLEANUP_BATCH);
                queue.truncate(MAX_CLEANUP_BATCH);
                (queue, rem)
            }
        };

        let matched = target_ids.len();
        let mut cleaned = 0usize;
        let mut records_deleted = 0usize;
        let mut sessions_deleted = 0u32;
        let mut sessions_unbound = 0u32;
        let mut worktrees_removed = 0usize;
        let mut kept_worktrees: Vec<Value> = Vec::new();
        let mut skipped: Vec<Value> = Vec::new();
        let mut failed: Vec<Value> = Vec::new();
        let mut any_state_mutated = false;
        let mut branch_cache = RepoBranchCache::default();

        for tid in target_ids {
            match self
                .cleanup_single_ended_task(
                    &tid,
                    Some(bot_id),
                    Some(&mut branch_cache),
                    delete_records,
                    dry_run,
                    actor,
                )
                .await
            {
                Ok(outcome) => {
                    sessions_deleted += outcome.sessions_deleted;
                    sessions_unbound += outcome.sessions_unbound;
                    if outcome.record_deleted {
                        records_deleted += 1;
                    }
                    if outcome.worktree.status == WorktreeCleanupStatus::Removed {
                        worktrees_removed += 1;
                    }
                    if matches!(
                        outcome.worktree.status,
                        WorktreeCleanupStatus::KeptDirty
                            | WorktreeCleanupStatus::KeptUnmerged
                            | WorktreeCleanupStatus::Error
                    ) {
                        kept_worktrees.push(json!({
                            "taskId": outcome.task_id,
                            "title": outcome.title,
                            "path": outcome.worktree.path.as_deref().unwrap_or(""),
                            "branch": outcome.worktree.branch.as_deref().unwrap_or(""),
                            "reason": outcome.worktree.reason.unwrap_or("error"),
                        }));
                    }
                    any_state_mutated |= outcome.mutated;

                    if let Some(err) = outcome.error {
                        failed.push(json!({ "taskId": outcome.task_id, "error": err }));
                    } else if outcome.record_deleted {
                        cleaned += 1;
                    } else if let Some(conflict) = outcome.record_delete_conflict {
                        match conflict {
                            RecordDeleteConflict::NotTerminal(Some(st)) => {
                                skipped.push(json!({
                                    "taskId": outcome.task_id,
                                    "reason": "notEnded",
                                    "state": st.as_str(),
                                }));
                            }
                            RecordDeleteConflict::NotTerminal(None) => {
                                skipped.push(json!({
                                    "taskId": outcome.task_id,
                                    "reason": "notEnded",
                                }));
                            }
                            RecordDeleteConflict::PendingInteraction => {
                                skipped.push(json!({
                                    "taskId": outcome.task_id,
                                    "reason": "pendingInteraction",
                                }));
                            }
                            RecordDeleteConflict::NotFound => {
                                skipped.push(json!({
                                    "taskId": outcome.task_id,
                                    "reason": "notFound",
                                }));
                            }
                        }
                    } else if outcome.already_clean {
                        skipped.push(json!({ "taskId": outcome.task_id, "reason": "alreadyClean" }));
                    } else if outcome.cleaned {
                        cleaned += 1;
                    } else if outcome.worktree.status == WorktreeCleanupStatus::KeptDirty {
                        skipped.push(json!({ "taskId": outcome.task_id, "reason": "worktreeDirty" }));
                    } else if outcome.worktree.status == WorktreeCleanupStatus::KeptUnmerged {
                        skipped.push(json!({ "taskId": outcome.task_id, "reason": "worktreeUnmerged" }));
                    } else if outcome.worktree.status == WorktreeCleanupStatus::Error {
                        failed.push(json!({
                            "taskId": outcome.task_id,
                            "error": outcome.worktree.error.unwrap_or_else(|| "Worktree cleanup failed".into()),
                        }));
                    } else {
                        skipped.push(json!({ "taskId": outcome.task_id, "reason": "alreadyClean" }));
                    }
                }
                Err(e) => match app_err_key(&e) {
                    Some("bots.taskNotFound") => {
                        skipped.push(json!({ "taskId": tid, "reason": "notFound" }));
                    }
                    Some("bots.taskStillActive") => {
                        let state = self
                            .store
                            .task(&tid)
                            .ok()
                            .filter(|row| row.bot_id == bot_id)
                            .map(|row| row.state.as_str().to_string());
                        if let Some(st) = state {
                            skipped.push(json!({
                                "taskId": tid,
                                "reason": "notEnded",
                                "state": st,
                            }));
                        } else {
                            skipped.push(json!({
                                "taskId": tid,
                                "reason": "notEnded",
                            }));
                        }
                    }
                    Some("bots.taskHasPendingInteraction") => {
                        skipped.push(json!({ "taskId": tid, "reason": "pendingInteraction" }));
                    }
                    _ => {
                        failed.push(json!({ "taskId": tid, "error": format!("{e:#}") }));
                    }
                },
            }
        }

        if !dry_run && any_state_mutated {
            self.changed();
        }

        let mut resp = json!({
            "ok": true,
            "botId": bot_id,
            "dryRun": dry_run,
            "deleteRecords": delete_records,
            "matched": matched,
            "cleaned": cleaned,
            "recordsDeleted": records_deleted,
            "sessionsDeleted": sessions_deleted,
            "sessionsUnbound": sessions_unbound,
            "worktreesRemoved": worktrees_removed,
            "worktreesKept": kept_worktrees.len(),
            "keptWorktrees": kept_worktrees,
            "skipped": skipped,
            "failed": failed,
            "hasMore": remaining > 0,
            "remaining": remaining,
        });
        if dry_run {
            if delete_records {
                resp["wouldDeleteRecords"] = json!(records_deleted);
                resp["note"] = json!(
                    "Dry-run preview only; no sessions, worktrees, or task records were modified."
                );
            } else {
                resp["note"] =
                    json!("Dry-run preview only; no sessions or worktrees were modified.");
            }
        }
        Ok(resp)
    }
}
