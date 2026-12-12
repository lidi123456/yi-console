use super::*;

pub(super) const OPENCODE_EFFORTS_SWEPT_KEY: &str = "opencode_efforts_swept";

/// The models a session's process reported, and the session's account then: after an account switch the list no
/// longer applies (the next process reports the new account's)
#[derive(Default)]
pub(super) struct SessionModels {
    pub(super) account: Option<String>,
    pub(super) list: Vec<ModelOption>,
}

/// `models.json` key: `codex` for the system login (and lists saved before they were kept per account),
/// `codex#<account id>` for an account
fn models_key(tool: ToolKind, account: Option<&str>) -> String {
    match account {
        Some(id) => format!("{}#{id}", tool.as_str()),
        None => tool.as_str().to_string(),
    }
}

pub(super) fn models_path() -> PathBuf {
    // Tests must never read or overwrite the real model lists
    #[cfg(test)]
    return std::env::temp_dir().join(format!("yi-agentd-test-models-{}.json", std::process::id()));
    #[cfg(not(test))]
    crate::paths::base_dir().join("models.json")
}

impl Hub {
    /// Switch model: recorded on the session (survives restarts), and the tool is told if the process is running
    /// For Cursor the choice takes effect at once: parameters come from the cache (values reset to the model's
    /// defaults), and the process switches before the next prompt. Nothing waits for Cursor to confirm
    pub fn set_model(self: &Arc<Self>, id: &str, model: &str) -> Result<()> {
        let rt = self.get(id)?;
        let running = self.running_tx(&rt);
        let models = self.models_for(&rt);
        let mut discover = false;
        let mut carried = vec![];
        let mut effort_cleared = false;
        let Some(info) = self.persist_info(&rt, |i| {
            if i.mode == SessionMode::Terminal {
                return false;
            }
            let cursor = i.tool == ToolKind::Cursor && i.mode == SessionMode::Structured;
            // Picking the model the session is already on keeps its parameters
            if cursor && i.model.as_deref() == Some(model) {
                return false;
            }
            i.model = Some(model.to_string()).filter(|m| !m.is_empty());
            let next_effort = sanitize_effort(i.tool, i.model.as_deref(), i.effort.clone(), &models);
            effort_cleared = i.effort.is_some() && next_effort.is_none();
            i.effort = next_effort;
            if cursor {
                let mut cached = (!model.is_empty()).then(|| self.stored_config(base_model(model))).flatten();
                // Values the new model also offers carry over (Fast from one Grok to another); the rest start at the default
                for o in cached.iter_mut().flatten() {
                    let old = i.model_config_options.iter().find(|p| p.id == o.id || p.category == "thought_level" && o.category == "thought_level");
                    if let Some(v) = old.map(|p| &p.current_value).filter(|v| !v.is_empty() && o.options.iter().any(|c| &c.value == *v)) {
                        o.current_value = v.clone();
                        carried.push((o.id.clone(), v.clone()));
                    }
                }
                i.model_config_pending = !model.is_empty() && cached.is_none();
                i.model_config_options = cached.unwrap_or_default();
                // A running process reads the parameters when it switches; otherwise a short probe does
                discover = i.model_config_pending && running.is_none();
            }
            true
        })? else {
            if rt.info.lock().unwrap().mode == SessionMode::Terminal {
                return Err(AppError::unsupported("model.terminalNoSwitch", "Switching models is not supported in terminal mode").into());
            }
            return Ok(());
        };
        if let Some(tx) = running {
            let _ = tx.send(AdapterCmd::SetModel(model.to_string()));
            if effort_cleared {
                let _ = tx.send(AdapterCmd::SetEffort(String::new()));
            }
            for (id, value) in carried {
                let _ = tx.send(AdapterCmd::SetModelConfig { id, value });
            }
        }
        if discover {
            self.discover_model_config(base_model(model), &info.cwd, info.account_id.clone());
        }
        Ok(())
    }

    /// Cached Cursor parameters for a model; parameters written into an old model string become the values
    pub(super) fn cached_config(&self, model: &str) -> Option<Vec<ModelConfigOption>> {
        let mut options = self.stored_config(base_model(model))?;
        for (id, value) in legacy_params(model) {
            if let Some(o) = options.iter_mut().find(|o| o.id == id || is_effort_alias(&id) && o.category == "thought_level") {
                if o.options.iter().any(|c| c.value == value) { o.current_value = value; }
            }
        }
        Some(options)
    }

    /// A model's cached parameters. "No parameters" counts only once Cursor said so again since this daemon started:
    /// an answer cut short (Cursor fetches the model list from its server on every switch) once cached that for
    /// grok-4.7, and nothing asked again
    pub(super) fn stored_config(&self, model: &str) -> Option<Vec<ModelConfigOption>> {
        let options = self.store.model_config(model).ok().flatten()?;
        if options.is_empty() && !self.config_checked.lock().unwrap().contains(model) { return None; }
        Some(options)
    }

    /// Cache what Cursor reported for a model. An empty list never replaces known parameters: models don't lose
    /// them, answers do get cut short
    pub(super) fn save_config(&self, model: &str, options: &[ModelConfigOption]) {
        if options.is_empty() && self.store.model_config(model).ok().flatten().is_some_and(|o| !o.is_empty()) {
            crate::warn!("Cursor reported no parameters for {model}; keeping the cached ones");
            return;
        }
        let _ = self.store.save_model_config(model, options);
        self.config_checked.lock().unwrap().insert(model.to_string());
    }

    /// Parameters of a Cursor model for the new session page: from the cache, else asked from a short-lived
    /// Cursor process in `cwd` (several seconds)
    pub async fn model_config_for(
        self: &Arc<Self>,
        model: &str,
        cwd: &str,
        account_id: Option<&str>,
    ) -> Result<Vec<ModelConfigOption>> {
        let model = base_model(model);
        if let Some(options) = self.stored_config(model) { return Ok(options); }
        let cwd = Some(crate::paths::expand(cwd)).filter(|p| p.is_dir()).unwrap_or_else(crate::paths::home);
        let settings = self.settings.read().unwrap().clone();
        let options = crate::probe::cursor_model_config(self, &settings, model, &cwd, account_id).await?;
        self.save_config(model, &options);
        self.model_config_known(model, None);
        Ok(self.stored_config(model).unwrap_or(options))
    }

    /// Ask a short-lived Cursor process for a model's parameters, for a session whose process isn't running
    fn discover_model_config(self: &Arc<Self>, model: &str, cwd: &str, account_id: Option<String>) {
        static RUNNING: Mutex<Option<HashSet<String>>> = Mutex::new(None);
        if !RUNNING.lock().unwrap().get_or_insert_with(HashSet::new).insert(model.to_string()) {
            return;
        }
        let (hub, model, cwd) = (self.clone(), model.to_string(), PathBuf::from(cwd));
        tokio::spawn(async move {
            let settings = hub.settings.read().unwrap().clone();
            let found = crate::probe::cursor_model_config(&hub, &settings, &model, &cwd, account_id.as_deref()).await;
            RUNNING.lock().unwrap().get_or_insert_with(HashSet::new).remove(&model);
            match found {
                Ok(options) => {
                    hub.save_config(&model, &options);
                    hub.model_config_known(&model, None);
                }
                Err(e) => {
                    crate::warn!("reading Cursor parameters of {model} failed: {e}");
                    hub.model_config_known(&model, Some(()));
                }
            }
        });
    }

    /// The cache now has a model's parameters (or reading them failed): sessions waiting for them stop waiting
    pub(super) fn model_config_known(&self, model: &str, failed: Option<()>) {
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in sessions {
            self.persist_info_best_effort(&rt, |i| {
                if i.tool != ToolKind::Cursor || i.model.as_deref().map(base_model) != Some(model) {
                    return false;
                }
                if !i.model_config_pending && !i.model_config_options.is_empty() {
                    return false;
                }
                let options = if failed.is_none() {
                    i.model.as_deref().and_then(|m| self.cached_config(m)).unwrap_or_default()
                } else {
                    vec![]
                };
                if !i.model_config_pending && options.is_empty() {
                    return false;
                }
                if !options.is_empty() {
                    i.model = Some(model.to_string());
                }
                i.model_config_options = options;
                i.model_config_pending = false;
                true
            });
        }
    }

    /// Switch thinking level: recorded on the session, and the tool is told if running (immediate for Claude, next turn for Codex)
    pub fn set_effort(&self, id: &str, effort: &str) -> Result<()> {
        let rt = self.get(id)?;
        let models = self.models_for(&rt);
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            if i.mode == SessionMode::Terminal {
                return Err(AppError::unsupported("model.terminalNoEffort", "Changing thinking effort is not supported in terminal mode").into());
            }
            if !matches!(i.tool, ToolKind::Claude | ToolKind::Codex | ToolKind::Antigravity | ToolKind::Opencode | ToolKind::Pi | ToolKind::Acp) {
                return Err(AppError::unsupported(
                    "model.toolNoEffort",
                    format!("{} does not support adjusting thinking effort", i.tool.as_str()),
                )
                .param("tool", i.tool.as_str())
                .into());
            }
            if !effort.is_empty() {
                if let Some(opt) = find_model_option(i.model.as_deref(), &models) {
                    if opt.efforts.is_empty() {
                        return Err(AppError::unsupported("model.currentNoEffort", "Current model does not support adjusting thinking effort").into());
                    }
                    if !opt.efforts.iter().any(|e| e == effort) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "model.effortUnsupported",
                            "Current model does not support this thinking effort level",
                        )
                        .into());
                    }
                }
            }
            i.effort = Some(effort.to_string()).filter(|m| !m.is_empty());
            i.clone()
        };
        self.store.save_session(&info)?;
        self.broadcast_updated(&info);
        drop(_persist);
        if let Some(tx) = self.running_tx(&rt) {
            let _ = tx.send(AdapterCmd::SetEffort(effort.to_string()));
        }
        Ok(())
    }

    /// Set an ACP parameter using only the choices reported for this session's current model.
    pub fn set_model_config(&self, id: &str, config_id: &str, value: &str) -> Result<()> {
        let rt = self.get(id)?;
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            if i.mode != SessionMode::Structured || i.tool != ToolKind::Cursor {
                return Err(AppError::unsupported("model.sessionNoParams", "This session does not support adjusting model parameters").into());
            }
            let option = i
                .model_config_options
                .iter_mut()
                .find(|o| o.id == config_id)
                .ok_or_else(|| AppError::unsupported("model.paramUnsupported", "Current model does not support this parameter"))?;
            if !option.options.iter().any(|o| o.value == value) {
                return Err(AppError::coded(error_codes::INVALID_PARAMS, "model.paramValueInvalid", "Invalid model parameter value").into());
            }
            option.current_value = value.to_string();
            i.clone()
        };
        self.store.save_session(&info)?;
        self.broadcast_updated(&info);
        drop(_persist);
        if let Some(tx) = self.running_tx(&rt) {
            let _ = tx.send(AdapterCmd::SetModelConfig { id: config_id.into(), value: value.into() });
        }
        Ok(())
    }

    /// Models available to a session: those the tool reported on this start, otherwise the tool's last list
    pub fn session_models(self: &Arc<Self>, id: &str) -> Result<Value> {
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        // Opening the picker on a session that isn't running and whose model's parameters aren't cached
        if info.tool == ToolKind::Cursor && info.mode == SessionMode::Structured && info.model_config_options.is_empty()
            && !info.model_config_pending && self.running_tx(&rt).is_none() {
            if let Some(model) = info.model.as_deref().filter(|m| !m.is_empty()).filter(|m| self.cached_config(m).is_none()) {
                let model = base_model(model).to_string();
                self.set_info_any(&rt, |i| { i.model_config_pending = true; true });
                self.discover_model_config(&model, &info.cwd, info.account_id.clone());
            }
        }
        let models = self.models_for(&rt);
        // Upgrade a pre-effort or single-session-populated OpenCode list once in the background until
        // a full per-model effort sweep has completed (persisted in `daemon_meta`).
        if info.tool == ToolKind::Opencode
            && info.mode == SessionMode::Structured
            && !models.is_empty()
            && !self.opencode_efforts_swept.load(Ordering::Acquire)
            && !self.opencode_models_attempted.load(Ordering::Acquire)
        {
            let account = self.model_account(ToolKind::Opencode, info.account_id.as_deref());
            self.discover_opencode_models_bg(account);
        }
        Ok(json!({ "current": info.model, "models": models }))
    }

    /// The session's own list (while it is still on the account/custom ACP agent that reported it), else the saved
    /// one for its tool and account/agent. Locks `rt.info`: callers must not hold it
    pub(super) fn models_for(&self, rt: &SessionRt) -> Vec<ModelOption> {
        let (tool, account_id, acp_agent_id) = {
            let i = rt.info.lock().unwrap();
            (i.tool, i.account_id.clone(), i.acp_agent_id.clone())
        };
        // The account (or custom ACP agent id) a launch now would use
        let scope = self.model_scope(tool, account_id.as_deref(), acp_agent_id.as_deref());
        {
            let proc = rt.proc.lock().unwrap();
            if !proc.models.list.is_empty() && proc.models.account == scope {
                return proc.models.list.clone();
            }
        }
        self.saved_or_fallback(tool, scope.as_deref())
    }

    /// The cache/model/command scope discriminator: for `ToolKind::Acp`, the `acp_agent_id`;
    /// for all other tools, the resolved account id (`None` = system login).
    pub fn model_scope(
        &self,
        tool: ToolKind,
        account_id: Option<&str>,
        acp_agent_id: Option<&str>,
    ) -> Option<String> {
        if tool == ToolKind::Acp {
            acp_agent_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            self.model_account(tool, account_id)
        }
    }

    /// The account a model list belongs to: `requested` (the active one when `None`); `None` = the system login
    pub fn model_account(&self, tool: ToolKind, requested: Option<&str>) -> Option<String> {
        self.accounts.resolve_id(tool, requested)
    }

    /// Saved list of `tool` on `account` (resolved), exactly
    pub fn saved_models(&self, tool: ToolKind, account: Option<&str>) -> Option<Vec<ModelOption>> {
        self.tool_models.lock().unwrap().get(&models_key(tool, account)).cloned()
    }

    /// Saved list on `account` (resolved). An account that hasn't reported one yet gets the system login's list,
    /// which is also where lists saved before they were kept per account are.
    /// For `ToolKind::Acp`, each custom agent has its own isolated catalog and never falls back to a bare `"acp"` key.
    pub fn saved_or_fallback(&self, tool: ToolKind, account: Option<&str>) -> Vec<ModelOption> {
        self.saved_models(tool, account)
            .or_else(|| {
                if tool == ToolKind::Acp {
                    None
                } else {
                    account.and_then(|_| self.saved_models(tool, None))
                }
            })
            .unwrap_or_default()
    }

    /// Saved list of `tool` on the `requested` account (the active one when `None`), see `saved_or_fallback`
    pub fn cached_models(&self, tool: ToolKind, requested: Option<&str>) -> Vec<ModelOption> {
        self.saved_or_fallback(tool, self.model_account(tool, requested).as_deref())
    }

    /// Whether `account` (resolved) has a list of its own
    pub fn has_saved_models(&self, tool: ToolKind, account: Option<&str>) -> bool {
        self.saved_models(tool, account).is_some()
    }

    /// Whether `tools.models` should probe `tool` on `account`: either nothing is saved yet, or
    /// OpenCode has not yet completed a full per-model effort sweep and has not yet been attempted
    /// since this daemon started.
    pub fn needs_models_probe(&self, tool: ToolKind, account: Option<&str>) -> bool {
        if self.saved_models(tool, account).is_none() {
            return true;
        }
        tool == ToolKind::Opencode
            && !self.opencode_efforts_swept.load(Ordering::Acquire)
            && !self.opencode_models_attempted.load(Ordering::Acquire)
    }

    /// Record the outcome of an OpenCode effort sweep. Always marks the current daemon run as attempted
    /// (avoiding repeated 90 s stalls when probing fails or hits the 25 s sweep budget); only a complete
    /// sweep persists `opencode_efforts_swept` across restarts.
    pub fn mark_opencode_probe_result(&self, complete: bool) {
        self.opencode_models_attempted.store(true, Ordering::Release);
        if complete {
            self.opencode_efforts_swept.store(true, Ordering::Release);
            let _ = self.store.meta_set(OPENCODE_EFFORTS_SWEPT_KEY, "1");
        }
    }

    pub(super) fn opencode_needs_background_sweep(&self) -> bool {
        !self.opencode_efforts_swept.load(Ordering::Acquire)
            && !self.opencode_models_attempted.load(Ordering::Acquire)
    }

    /// Update a single model's cached `efforts` in `models.json` when a live session learns them
    /// (e.g. OpenCode switching to a model via `session/set_config_option`).
    pub(super) fn update_model_efforts(
        &self,
        tool: ToolKind,
        account: Option<&str>,
        model_id: &str,
        efforts: &[String],
    ) {
        let mut m = self.tool_models.lock().unwrap();
        let key = models_key(tool, account);
        let Some(list) = m.get_mut(&key) else {
            return;
        };
        let Some(entry) = list.iter_mut().find(|o| o.id == model_id) else {
            return;
        };
        if entry.efforts == efforts {
            return;
        }
        entry.efforts = efforts.to_vec();
        if let Ok(b) = serde_json::to_vec(&*m) {
            let _ = std::fs::write(models_path(), b);
        }
    }

    /// Single-flight OpenCode model+effort probe shared by `tools.models` and background `session.models`
    /// upgrades so concurrent callers never spawn duplicate `opencode acp` sweeps and failed probes on an
    /// existing cache mark this daemon run as attempted instead of stalling every picker open.
    pub async fn probe_opencode_models_once(
        self: &Arc<Self>,
        account: Option<String>,
        had_cached: bool,
    ) -> Vec<ModelOption> {
        let _guard = self.opencode_probe_lock.lock().await;
        if !self.needs_models_probe(ToolKind::Opencode, account.as_deref()) {
            return self.saved_or_fallback(ToolKind::Opencode, account.as_deref());
        }
        let settings = self.settings.read().unwrap().clone();
        match crate::probe::models_detailed(self, ToolKind::Opencode, &settings, account.as_deref()).await {
            Ok(res) if !res.models.is_empty() => {
                let complete = res.efforts_complete();
                self.mark_opencode_probe_result(complete);
                self.apply_refreshed_models_with_scope(
                    ToolKind::Opencode,
                    account.as_deref(),
                    &res.models,
                    res.authoritative_efforts.as_ref(),
                )
            }
            Ok(_) => {
                if had_cached || self.saved_models(ToolKind::Opencode, account.as_deref()).is_some() {
                    self.mark_opencode_probe_result(false);
                }
                self.saved_or_fallback(ToolKind::Opencode, account.as_deref())
            }
            Err(e) => {
                if had_cached || self.saved_models(ToolKind::Opencode, account.as_deref()).is_some() {
                    self.mark_opencode_probe_result(false);
                }
                crate::warn!("refreshing OpenCode model efforts failed: {e}");
                self.saved_or_fallback(ToolKind::Opencode, account.as_deref())
            }
        }
    }

    /// One-shot background refresh for an OpenCode `models.json` cache that has not yet completed a full
    /// per-model effort sweep.
    pub(super) fn discover_opencode_models_bg(self: &Arc<Self>, account: Option<String>) {
        if !self.opencode_needs_background_sweep() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .opencode_models_probing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let hub = self.clone();
        handle.spawn(async move {
            let _ = hub.probe_opencode_models_once(account, true).await;
            hub.opencode_models_probing.store(false, Ordering::Release);
        });
    }

    /// Save what the tool reported on `account` (resolved; `None` = the system login)
    /// Returns false when nothing was saved: an empty list, or a Cursor list cut short against what is saved
    pub fn remember_models_for(&self, tool: ToolKind, account: Option<&str>, models: &[ModelOption]) -> bool {
        if models.is_empty() {
            return false;
        }
        // One lock for the check and the write, so a concurrent full list can't be replaced by a short one checked
        // against an older state. Only this account's own list says a list was cut short: another account (or the
        // system login) may simply offer more models
        let mut m = self.tool_models.lock().unwrap();
        let key = models_key(tool, account);
        if let Some(previous) = m.get(&key) {
            if short_cursor_list(tool, models, previous) {
                return false;
            }
            if previous.as_slice() == models {
                return true;
            }
        }
        m.insert(key, models.to_vec());
        if let Ok(b) = serde_json::to_vec(&*m) {
            let _ = std::fs::write(models_path(), b);
        }
        true
    }

    /// The user asked for the model list again: a short-lived process of the tool reports it (running processes
    /// report theirs only when they start). Updates the saved list and the sessions of this tool on the same
    /// account, running ones included, and returns the saved list. `probed_account` is resolved by the caller
    /// before anything else (`model_account`): the active account may change while the probe runs
    pub async fn refresh_models(self: &Arc<Self>, tool: ToolKind, probed_account: Option<String>) -> Result<Vec<ModelOption>> {
        if !tool.has_process() {
            return Err(AppError::unsupported("model.toolHasNoModels", "This tool has no selectable models").into());
        }
        let settings = self.settings.read().unwrap().clone();
        if tool == ToolKind::Acp {
            let agent_id = probed_account
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "acp.agentRequired",
                        "Missing custom ACP agent ID",
                    )
                })?;
            let agent = crate::acp_agents::find(&settings, agent_id)
                .cloned()
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "acp.agentNotFound",
                        format!("Custom ACP agent not found: {agent_id}"),
                    )
                    .param("name", agent_id)
                })?;
            if !agent.enabled {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "acp.agentDisabled",
                    format!("Custom ACP agent is disabled: {}", agent.name),
                )
                .param("name", agent.name)
                .into());
            }
            let models = crate::probe::acp_agent_models(&agent).await?;
            if models.is_empty() {
                return Err(AppError::i18n(
                    "model.emptyList",
                    format!("{} returned no models", agent.name),
                )
                .param("tool", agent.name)
                .into());
            }
            return Ok(self.apply_refreshed_models_with_scope(
                ToolKind::Acp,
                Some(&agent.id),
                &models,
                None,
            ));
        }
        let started = std::time::Instant::now();
        // Cursor asks its server for the list on every session/new; when that request fails it lists nothing or a
        // few models (`short_cursor_list`), measured against this account's own saved list
        let saved = self.saved_models(tool, probed_account.as_deref()).unwrap_or_default();
        let incomplete = |m: &[ModelOption]| m.is_empty() || short_cursor_list(tool, m, &saved);
        let mut probed = crate::probe::models_detailed(self, tool, &settings, probed_account.as_deref()).await?;
        // Usually a passing failure: one more try, within what is left of the budget (dropping the probe ends its process)
        let left = crate::probe::MODELS_BUDGET.saturating_sub(started.elapsed());
        if tool == ToolKind::Cursor && incomplete(&probed.models) && left >= std::time::Duration::from_secs(20) {
            let again = crate::probe::models_detailed(self, tool, &settings, probed_account.as_deref());
            probed = tokio::time::timeout(left, again)
                .await
                .map_err(|_| AppError::timeout("model.cursorQueryTimeout", "Timed out querying Cursor models"))??;
        }
        if probed.models.is_empty() {
            return Err(AppError::i18n(
                "model.emptyList",
                format!("{} returned no models", tool.as_str()),
            )
            .param("tool", tool.as_str())
            .into());
        }
        // Reported as a failure, not as "no change": the saved list is kept
        if incomplete(&probed.models) {
            return Err(AppError::i18n(
                "model.cursorIncompleteList",
                format!(
                    "Cursor returned an incomplete model list ({} vs {} previously); kept previous list, please try again later",
                    probed.models.len(),
                    saved.len()
                ),
            )
            .param("count", probed.models.len())
            .param("prev", saved.len())
            .into());
        }
        if tool == ToolKind::Opencode {
            self.mark_opencode_probe_result(probed.efforts_complete());
        }
        Ok(self.apply_refreshed_models_with_scope(
            tool,
            probed_account.as_deref(),
            &probed.models,
            probed.authoritative_efforts.as_ref(),
        ))
    }

    /// Save a list `probed_account` (already resolved; `None` = the tool has no account) reported, and hand it to
    /// the sessions of `tool` that resolve to that account now; returns the saved list.
    pub fn apply_refreshed_models(&self, tool: ToolKind, probed_account: Option<&str>, models: &[ModelOption]) -> Vec<ModelOption> {
        self.apply_refreshed_models_with_scope(tool, probed_account, models, None)
    }

    /// Same as `apply_refreshed_models`, scoped by `authoritative_efforts`: when `Some(inspected)`, models not
    /// in `inspected` keep any previously cached `efforts` (in both `models.json` and per-session model lists)
    /// and never clear a session's active `effort` just because a partial sweep did not reach them.
    pub fn apply_refreshed_models_with_scope(
        &self,
        tool: ToolKind,
        probed_account: Option<&str>,
        models: &[ModelOption],
        authoritative_efforts: Option<&HashSet<String>>,
    ) -> Vec<ModelOption> {
        let mut merged = models.to_vec();
        if let Some(inspected) = authoritative_efforts {
            let previous = self.saved_models(tool, probed_account).unwrap_or_default();
            for m in &mut merged {
                if !inspected.contains(&m.id) && m.efforts.is_empty() {
                    if let Some(prev) = previous.iter().find(|p| p.id == m.id && !p.efforts.is_empty()) {
                        m.efforts = prev.efforts.clone();
                        if m.default_effort.is_empty() {
                            m.default_effort = prev.default_effort.clone();
                        }
                    }
                }
            }
        }
        self.remember_models_for(tool, probed_account, &merged);
        // A cut-short Cursor list is not saved (see `short_cursor_list`), the saved one stays in effect
        let effective = self.saved_or_fallback(tool, probed_account);
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in sessions {
            // Checked and changed under the session's lock: an account switch in between would otherwise get
            // this account's list
            let mut cleared_on = None;
            self.set_info_any(&rt, |i| {
                if i.tool != tool
                    || self
                        .model_scope(tool, i.account_id.as_deref(), i.acp_agent_id.as_deref())
                        .as_deref()
                        != probed_account
                {
                    return false;
                }
                let model_authoritative = match (authoritative_efforts, i.model.as_deref().filter(|s| !s.is_empty())) {
                    (Some(inspected), Some(mid)) => inspected.contains(mid),
                    _ => true,
                };
                let next_effort = if model_authoritative {
                    sanitize_effort(i.tool, i.model.as_deref(), i.effort.clone(), &effective)
                } else {
                    i.effort.clone()
                };
                {
                    let mut proc = rt.proc.lock().unwrap();
                    // Sessions without a list of their own already read the saved one
                    if !proc.models.list.is_empty() {
                        let mut session_list = effective.clone();
                        if let Some(inspected) = authoritative_efforts {
                            for m in &mut session_list {
                                if !inspected.contains(&m.id) && m.efforts.is_empty() {
                                    if let Some(prev) = proc.models.list.iter().find(|p| p.id == m.id && !p.efforts.is_empty()) {
                                        m.efforts = prev.efforts.clone();
                                        if m.default_effort.is_empty() {
                                            m.default_effort = prev.default_effort.clone();
                                        }
                                    }
                                }
                            }
                        }
                        proc.models = SessionModels { account: probed_account.map(str::to_string), list: session_list };
                    }
                    if i.effort != next_effort && next_effort.is_none() {
                        cleared_on = Some(proc.generation);
                    }
                }
                if i.effort == next_effort {
                    return false;
                }
                i.effort = next_effort;
                true
            });
            // The running adapter still holds the old level; tell it, as `set_model` does. Only the process that ran
            // when the check passed: a later one starts with the session's (already cleared) level
            if let Some(gen) = cleared_on {
                let proc = rt.proc.lock().unwrap();
                if proc.generation == gen {
                    if let Some(tx) = proc.running_tx() {
                        let _ = tx.send(AdapterCmd::SetEffort(String::new()));
                    }
                }
            }
        }
        effective
    }

    /// `refresh_models` for the session's tool and account (or custom ACP agent), answering like `session_models`
    pub async fn refresh_session_models(self: &Arc<Self>, id: &str) -> Result<Value> {
        let rt = self.get(id)?;
        let (tool, account_id, acp_agent_id) = {
            let i = rt.info.lock().unwrap();
            (i.tool, i.account_id.clone(), i.acp_agent_id.clone())
        };
        let scope = self.model_scope(tool, account_id.as_deref(), acp_agent_id.as_deref());
        self.refresh_models(tool, scope).await?;
        let hub = self.clone();
        let id = id.to_string();
        let mut v = tokio::task::spawn_blocking(move || hub.session_models(&id)).await??;
        // Older daemons ignore `refresh` and answer the same shape; this tells the client a refresh happened
        v["refreshed"] = json!(true);
        Ok(v)
    }
}

/// Cursor fills its model list from a server request of its own; when that fails it falls back to a tiny placeholder
/// list (1-4 models: Auto / current / recent). Far fewer than the saved list alongside <= 4 entries signals a truncated failure.
fn short_cursor_list(tool: ToolKind, models: &[ModelOption], saved: &[ModelOption]) -> bool {
    tool == ToolKind::Cursor && models.len() <= 4 && models.len() * 2 < saved.len()
}

/// `grok-4.7[context=256k]` (the old single-string form) -> `grok-4.7`
pub(super) fn base_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

/// `grok-4.7[context=256k,fast=true]` -> [(context, 256k), (fast, true)]
pub(super) fn legacy_params(model: &str) -> Vec<(String, String)> {
    let Some((_, params)) = model.split_once('[') else { return vec![] };
    params.trim_end_matches(']').split(',').filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect()
}

/// The old model string used `reasoning_effort` for every model; Cursor now names the reasoning control per model
pub(super) fn is_effort_alias(id: &str) -> bool {
    matches!(id, "reasoning" | "reasoning_effort" | "effort")
}

/// Look up a model option the same way the picker does: exact id, else resolved model id (preferring non-"default")
fn find_model_option<'a>(model: Option<&str>, models: &'a [ModelOption]) -> Option<&'a ModelOption> {
    let Some(cur) = model.filter(|m| !m.is_empty()) else {
        return models.iter().find(|o| o.id == "default");
    };
    models
        .iter()
        .find(|o| o.id == cur)
        .or_else(|| models.iter().find(|o| o.resolved == cur && o.id != "default"))
        .or_else(|| models.iter().find(|o| o.resolved == cur))
}

/// Drop a remembered thinking level when the selected model is in `models` and does not support it
/// (including models that offer no thinking levels). Unknown models / empty lists keep the level untouched.
pub(super) fn sanitize_effort(
    tool: ToolKind,
    model: Option<&str>,
    effort: Option<String>,
    models: &[ModelOption],
) -> Option<String> {
    let effort = effort.filter(|e| !e.is_empty())?;
    if !matches!(tool, ToolKind::Claude | ToolKind::Codex | ToolKind::Antigravity | ToolKind::Opencode | ToolKind::Pi | ToolKind::Acp) {
        return None;
    }
    let Some(opt) = find_model_option(model, models) else {
        return Some(effort);
    };
    opt.efforts.iter().any(|e| e == &effort).then_some(effort)
}
