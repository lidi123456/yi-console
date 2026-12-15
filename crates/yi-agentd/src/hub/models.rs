use super::*;

/// The models a session's process reported, and the session's scope (account or custom ACP slug) then:
/// after an account switch the list no longer applies (the next process reports the new account's).
#[derive(Default)]
pub(super) struct SessionModels {
    pub(super) account: Option<String>,
    pub(super) list: Vec<ModelOption>,
}

/// `models.json` key: `<agent>` for the system login (and lists saved before they were kept per account),
/// `<agent>#<scope>` for an isolated account, and `acp#<slug>` for custom ACP agents (backward-compatible disk layout).
fn models_key(tool: ToolKind, account: Option<&str>) -> String {
    match account {
        Some(id) => format!("{}#{id}", tool.as_str()),
        None => tool.as_str().to_string(),
    }
}

fn models_key_for_agent(agent: &AgentId, scope: Option<&str>) -> String {
    if let Some(slug) = agent.custom_acp_slug() {
        return format!("acp#{slug}");
    }
    match scope {
        Some(id) => format!("{}#{id}", agent.as_str()),
        None => agent.as_str().to_string(),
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
    fn resolve_agent_for_model(&self, agent_id: &AgentId) -> Option<Arc<dyn crate::agents::AiAgent>> {
        let settings = self.settings.read().unwrap().clone();
        self.agents.resolve(agent_id, &settings)
    }

    fn resolve_legacy_agent(
        &self,
        tool: ToolKind,
        scope_hint: Option<&str>,
    ) -> Option<Arc<dyn crate::agents::AiAgent>> {
        let settings = self.settings.read().unwrap().clone();
        self.agents.resolve_legacy(tool, scope_hint, &settings)
    }

    /// Switch model: recorded on the session (survives restarts), and the agent is told if the process is running.
    /// For agents with dynamic model parameters, cached parameter values apply immediately (carrying over matching
    /// options) and unknown models trigger background discovery when no process is running.
    pub fn set_model(self: &Arc<Self>, id: &str, model: &str) -> Result<()> {
        let rt = self.get(id)?;
        let running = self.running_tx(&rt);
        let models = self.models_for(&rt);
        let settings = self.settings.read().unwrap().clone();
        let mut discover: Option<(AgentId, String)> = None;
        let mut carried = vec![];
        let mut effort_cleared = false;
        let Some(info) = self.persist_info(&rt, |i| {
            if i.mode == SessionMode::Terminal {
                return false;
            }
            let agent = self.agents.resolve_session(i, &settings);
            let supports_config = i.mode == SessionMode::Structured
                && agent
                    .as_ref()
                    .is_some_and(|a| a.model_policy().supports_model_config());
            // Picking the model the session is already on keeps its parameters.
            if supports_config && i.model.as_deref() == Some(model) {
                return false;
            }
            i.model = Some(model.to_string()).filter(|m| !m.is_empty());
            let next_effort =
                self.sanitize_effort_for_info(i, i.model.as_deref(), i.effort.clone(), &models);
            effort_cleared = i.effort.is_some() && next_effort.is_none();
            i.effort = next_effort;
            if supports_config {
                let norm = agent
                    .as_ref()
                    .map(|a| a.model_policy().normalize_model_id(model))
                    .unwrap_or_else(|| base_model(model));
                let aid = i.agent_id();
                let mut cached = (!model.is_empty())
                    .then(|| aid.as_ref().and_then(|a| self.stored_config_for(a, norm)))
                    .flatten();
                // Values the new model also offers carry over; the rest start at the default.
                for o in cached.iter_mut().flatten() {
                    let old = i.model_config_options.iter().find(|p| {
                        p.id == o.id
                            || p.category == "thought_level" && o.category == "thought_level"
                    });
                    if let Some(v) = old
                        .map(|p| &p.current_value)
                        .filter(|v| !v.is_empty() && o.options.iter().any(|c| &c.value == *v))
                    {
                        o.current_value = v.clone();
                        carried.push((o.id.clone(), v.clone()));
                    }
                }
                i.model_config_pending = !model.is_empty() && cached.is_none();
                i.model_config_options = cached.unwrap_or_default();
                // A running process reads the parameters when it switches; otherwise a short probe does.
                if i.model_config_pending && running.is_none() {
                    if let Some(aid) = aid {
                        discover = Some((aid, norm.to_string()));
                    }
                }
            }
            true
        })? else {
            if rt.info.lock().unwrap().mode == SessionMode::Terminal {
                return Err(AppError::unsupported(
                    "model.terminalNoSwitch",
                    "Switching models is not supported in terminal mode",
                )
                .into());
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
        if let Some((aid, norm)) = discover {
            self.discover_model_config(&aid, &norm, &info.cwd, info.account_id.clone());
        }
        Ok(())
    }

    /// Cached dynamic parameters for a model; legacy `[k=v]` parameters encoded in an old model string
    /// become the initial selected values.
    pub(crate) fn cached_config_for(
        &self,
        agent_id: &AgentId,
        model: &str,
    ) -> Option<Vec<ModelConfigOption>> {
        let norm = self
            .resolve_agent_for_model(agent_id)
            .map(|a| a.model_policy().normalize_model_id(model).to_string())
            .unwrap_or_else(|| base_model(model).to_string());
        let mut options = self.stored_config_for(agent_id, &norm)?;
        for (id, value) in legacy_params(model) {
            if let Some(o) = options
                .iter_mut()
                .find(|o| o.id == id || is_effort_alias(&id) && o.category == "thought_level")
            {
                if o.options.iter().any(|c| c.value == value) {
                    o.current_value = value;
                }
            }
        }
        Some(options)
    }

    /// A model's cached parameters. An empty parameter list counts only once the agent's model policy
    /// confirms it since daemon startup (preventing truncated answers from sticking forever).
    pub(crate) fn stored_config_for(
        &self,
        agent_id: &AgentId,
        model: &str,
    ) -> Option<Vec<ModelConfigOption>> {
        let options = self.store.model_config(model).ok().flatten()?;
        if options.is_empty() {
            let confirmed = self
                .resolve_agent_for_model(agent_id)
                .map_or(true, |a| a.model_policy().is_empty_config_confirmed(model));
            if !confirmed {
                return None;
            }
        }
        Some(options)
    }

    /// Cache reported parameters for a model. An empty list never replaces known parameters:
    /// models don't lose them, answers do get cut short.
    pub(crate) fn save_config_for(
        &self,
        agent_id: &AgentId,
        model: &str,
        options: &[ModelConfigOption],
    ) {
        if options.is_empty()
            && self
                .store
                .model_config(model)
                .ok()
                .flatten()
                .is_some_and(|o| !o.is_empty())
        {
            crate::warn!(
                "{} reported no parameters for {model}; keeping the cached ones",
                agent_id.as_str()
            );
            return;
        }
        let _ = self.store.save_model_config(model, options);
        if let Some(agent) = self.resolve_agent_for_model(agent_id) {
            agent.model_policy().mark_config_confirmed(model);
        }
    }

    /// Dynamic parameters of an agent's model for the new-session page: from the cache, else queried
    /// from the agent's `AgentProbe::probe_model_config`.
    pub async fn model_config_for(
        self: &Arc<Self>,
        agent_id: &AgentId,
        model: &str,
        cwd: &str,
        account_id: Option<&str>,
    ) -> Result<Vec<ModelConfigOption>> {
        let settings = self.settings.read().unwrap().clone();
        let agent = self.agents.resolve(agent_id, &settings).ok_or_else(|| {
            AppError::unsupported(
                "model.sessionNoParams",
                "This agent does not support adjusting model parameters",
            )
        })?;
        if !agent.model_policy().supports_model_config() {
            return Err(AppError::unsupported(
                "model.sessionNoParams",
                "This agent does not support adjusting model parameters",
            )
            .into());
        }
        let norm = agent.model_policy().normalize_model_id(model).to_string();
        if let Some(options) = self.stored_config_for(agent_id, &norm) {
            return Ok(options);
        }
        let cwd = Some(crate::paths::expand(cwd))
            .filter(|p| p.is_dir())
            .unwrap_or_else(crate::paths::home);
        let probe_fut = agent
            .probe()
            .and_then(|p| p.probe_model_config(self, &norm, &cwd, account_id))
            .ok_or_else(|| {
                AppError::unsupported(
                    "model.sessionNoParams",
                    "This agent does not support adjusting model parameters",
                )
            })?;
        let options = probe_fut.await?;
        self.save_config_for(agent_id, &norm, &options);
        self.model_config_known_for(agent_id, &norm, None);
        Ok(self.stored_config_for(agent_id, &norm).unwrap_or(options))
    }

    /// Ask a short-lived probe process for a model's parameters for a session whose process isn't running.
    pub(crate) fn discover_model_config(
        self: &Arc<Self>,
        agent_id: &AgentId,
        model: &str,
        cwd: &str,
        account_id: Option<String>,
    ) {
        static RUNNING: Mutex<Option<HashSet<String>>> = Mutex::new(None);
        let dedupe_key = format!("{}:{model}", agent_id.as_str());
        if !RUNNING
            .lock()
            .unwrap()
            .get_or_insert_with(HashSet::new)
            .insert(dedupe_key.clone())
        {
            return;
        }
        let (hub, agent_id, model, cwd) = (
            self.clone(),
            agent_id.clone(),
            model.to_string(),
            PathBuf::from(cwd),
        );
        tokio::spawn(async move {
            let settings = hub.settings.read().unwrap().clone();
            let found = match hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.probe().is_some())
            {
                Some(agent) => match agent
                    .probe()
                    .and_then(|p| p.probe_model_config(&hub, &model, &cwd, account_id.as_deref()))
                {
                    Some(fut) => fut.await,
                    None => Ok(vec![]),
                },
                None => Ok(vec![]),
            };
            RUNNING
                .lock()
                .unwrap()
                .get_or_insert_with(HashSet::new)
                .remove(&dedupe_key);
            match found {
                Ok(options) => {
                    hub.save_config_for(&agent_id, &model, &options);
                    hub.model_config_known_for(&agent_id, &model, None);
                }
                Err(e) => {
                    crate::warn!(
                        "reading {} parameters of {model} failed: {e}",
                        agent_id.as_str()
                    );
                    hub.model_config_known_for(&agent_id, &model, Some(()));
                }
            }
        });
    }

    /// The cache now has a model's parameters (or reading them failed): sessions waiting for them stop waiting.
    pub(crate) fn model_config_known_for(
        &self,
        agent_id: &AgentId,
        model: &str,
        failed: Option<()>,
    ) {
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in sessions {
            self.persist_info_best_effort(&rt, |i| {
                if i.agent_id().as_ref() != Some(agent_id)
                    || i.model.as_deref().map(base_model) != Some(model)
                {
                    return false;
                }
                if !i.model_config_pending && !i.model_config_options.is_empty() {
                    return false;
                }
                let options = if failed.is_none() {
                    i.model
                        .as_deref()
                        .and_then(|m| self.cached_config_for(agent_id, m))
                        .unwrap_or_default()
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

    /// Switch thinking level: recorded on the session, and the agent is told if running.
    pub fn set_effort(&self, id: &str, effort: &str) -> Result<()> {
        let rt = self.get(id)?;
        let models = self.models_for(&rt);
        let settings = self.settings.read().unwrap().clone();
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(
                AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted")
                    .into(),
            );
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            if i.mode == SessionMode::Terminal {
                return Err(AppError::unsupported(
                    "model.terminalNoEffort",
                    "Changing thinking effort is not supported in terminal mode",
                )
                .into());
            }
            let supports_effort = self
                .agents
                .resolve_session(&i, &settings)
                .map(|a| a.model_policy().supports_effort())
                .unwrap_or_else(|| i.agent_id().is_some_and(|id| id.is_custom_acp()));
            if !supports_effort {
                let name = i
                    .agent_id()
                    .map(|a| a.as_str().to_string())
                    .unwrap_or_else(|| i.tool.as_str().to_string());
                return Err(AppError::unsupported(
                    "model.toolNoEffort",
                    format!("{name} does not support adjusting thinking effort"),
                )
                .param("tool", i.tool.as_str())
                .param("agent", name)
                .into());
            }
            if !effort.is_empty() {
                if let Some(opt) = find_model_option(i.model.as_deref(), &models) {
                    if opt.efforts.is_empty() {
                        return Err(AppError::unsupported(
                            "model.currentNoEffort",
                            "Current model does not support adjusting thinking effort",
                        )
                        .into());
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

    /// Set a dynamic model config parameter using only the choices reported for this session's current model.
    pub fn set_model_config(&self, id: &str, config_id: &str, value: &str) -> Result<()> {
        let rt = self.get(id)?;
        let settings = self.settings.read().unwrap().clone();
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(
                AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted")
                    .into(),
            );
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            let supports_config = i.mode == SessionMode::Structured
                && self
                    .agents
                    .resolve_session(&i, &settings)
                    .is_some_and(|a| a.model_policy().supports_model_config());
            if !supports_config {
                return Err(AppError::unsupported(
                    "model.sessionNoParams",
                    "This session does not support adjusting model parameters",
                )
                .into());
            }
            let option = i
                .model_config_options
                .iter_mut()
                .find(|o| o.id == config_id)
                .ok_or_else(|| {
                    AppError::unsupported(
                        "model.paramUnsupported",
                        "Current model does not support this parameter",
                    )
                })?;
            if !option.options.iter().any(|o| o.value == value) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "model.paramValueInvalid",
                    "Invalid model parameter value",
                )
                .into());
            }
            option.current_value = value.to_string();
            i.clone()
        };
        self.store.save_session(&info)?;
        self.broadcast_updated(&info);
        drop(_persist);
        if let Some(tx) = self.running_tx(&rt) {
            let _ = tx.send(AdapterCmd::SetModelConfig {
                id: config_id.into(),
                value: value.into(),
            });
        }
        Ok(())
    }

    /// Models available to a session: those the agent reported on this start, otherwise the agent's last list.
    pub fn session_models(self: &Arc<Self>, id: &str) -> Result<Value> {
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        let models = self.models_for(&rt);
        let settings = self.settings.read().unwrap().clone();
        if let Some(agent) = self.agents.resolve_session(&info, &settings) {
            agent
                .model_policy()
                .on_session_models_open(self, &rt, &info, &models);
        }
        Ok(json!({ "current": info.model, "models": models }))
    }

    /// The session's own list (while it is still on the scope that reported it), else the saved
    /// one for its agent and scope. Locks `rt.info`: callers must not hold it.
    pub(super) fn models_for(&self, rt: &SessionRt) -> Vec<ModelOption> {
        let (agent_id, tool, account_id, acp_agent_id) = {
            let i = rt.info.lock().unwrap();
            (i.agent_id(), i.tool, i.account_id.clone(), i.acp_agent_id.clone())
        };
        let scope = if let Some(ref aid) = agent_id {
            self.agent_model_scope(aid, account_id.as_deref())
        } else {
            self.model_scope(tool, account_id.as_deref(), acp_agent_id.as_deref())
        };
        {
            let proc = rt.proc.lock().unwrap();
            if !proc.models.list.is_empty() && proc.models.account == scope {
                return proc.models.list.clone();
            }
        }
        if let Some(ref aid) = agent_id {
            self.saved_or_fallback_for(aid, scope.as_deref())
        } else {
            self.saved_or_fallback(tool, scope.as_deref())
        }
    }

    /// The cache/model/command scope discriminator delegated to the agent's `AgentModelPolicy`
    /// (custom ACP slug for custom ACP agents; resolved account ID for account-backed built-in agents).
    pub fn model_scope(
        &self,
        tool: ToolKind,
        account_id: Option<&str>,
        acp_agent_id: Option<&str>,
    ) -> Option<String> {
        if let Some(agent) = self.resolve_legacy_agent(tool, acp_agent_id) {
            return agent.model_policy().cache_scope(self, account_id);
        }
        if let Some(id) = AgentId::from_tool_kind(tool, acp_agent_id) {
            if let Some(slug) = id.custom_acp_slug() {
                return Some(slug.to_string());
            }
        }
        if acp_agent_id.is_some() {
            return acp_agent_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        self.model_account(tool, account_id)
    }

    /// Scope discriminator for an `AgentId` + optional requested account ID.
    pub fn agent_model_scope(&self, agent_id: &AgentId, account_id: Option<&str>) -> Option<String> {
        if let Some(agent) = self.resolve_agent_for_model(agent_id) {
            return agent.model_policy().cache_scope(self, account_id);
        }
        if let Some(slug) = agent_id.custom_acp_slug() {
            return Some(slug.to_string());
        }
        agent_id
            .to_tool_kind()
            .and_then(|t| self.model_account(t, account_id))
    }

    /// The account a model list belongs to: `requested` (the active one when `None`); `None` = the system login.
    pub fn model_account(&self, tool: ToolKind, requested: Option<&str>) -> Option<String> {
        AgentId::from_tool_kind(tool, None).and_then(|id| self.accounts.resolve_id(&id, requested))
    }

    /// Saved list of `tool` on `account` (resolved), exactly.
    pub fn saved_models(&self, tool: ToolKind, account: Option<&str>) -> Option<Vec<ModelOption>> {
        self.tool_models
            .lock()
            .unwrap()
            .get(&models_key(tool, account))
            .cloned()
    }

    /// Saved list of `agent_id` on `scope` (resolved), exactly.
    pub fn saved_models_for(
        &self,
        agent_id: &AgentId,
        scope: Option<&str>,
    ) -> Option<Vec<ModelOption>> {
        self.tool_models
            .lock()
            .unwrap()
            .get(&models_key_for_agent(agent_id, scope))
            .cloned()
    }

    /// Saved list on `scope` (resolved). Agents whose `AgentModelPolicy::fallback_to_system_list` is true
    /// fall back to the bare `<agent>` list when an account has not reported its own yet; custom ACP agents
    /// never fall back to a shared bare `"acp"` key.
    pub fn saved_or_fallback(&self, tool: ToolKind, account: Option<&str>) -> Vec<ModelOption> {
        let fallback_allowed = if let Some(agent) = self.resolve_legacy_agent(tool, account) {
            agent.model_policy().fallback_to_system_list()
        } else if let Some(id) = AgentId::from_tool_kind(tool, account) {
            !id.is_custom_acp()
        } else {
            false
        };
        self.saved_models(tool, account)
            .or_else(|| {
                if fallback_allowed {
                    account.and_then(|_| self.saved_models(tool, None))
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }

    /// Saved list of `agent_id` on `scope` (resolved), with policy-controlled fallback.
    pub fn saved_or_fallback_for(
        &self,
        agent_id: &AgentId,
        scope: Option<&str>,
    ) -> Vec<ModelOption> {
        let fallback_allowed = self
            .resolve_agent_for_model(agent_id)
            .map(|a| a.model_policy().fallback_to_system_list())
            .unwrap_or(!agent_id.is_custom_acp());
        self.saved_models_for(agent_id, scope)
            .or_else(|| {
                if fallback_allowed {
                    scope.and_then(|_| self.saved_models_for(agent_id, None))
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }

    /// Saved list of `tool` on the `requested` account (the active one when `None`), see `saved_or_fallback`.
    pub fn cached_models(&self, tool: ToolKind, requested: Option<&str>) -> Vec<ModelOption> {
        self.saved_or_fallback(tool, self.model_account(tool, requested).as_deref())
    }

    /// Whether `account` (resolved) has a list of its own.
    pub fn has_saved_models(&self, tool: ToolKind, account: Option<&str>) -> bool {
        self.saved_models(tool, account).is_some()
    }

    /// Whether `agents.models` / `tools.models` should probe `agent_id` on `scope`.
    pub fn needs_models_probe_for(&self, agent_id: &AgentId, scope: Option<&str>) -> bool {
        let has_saved = self.saved_models_for(agent_id, scope).is_some();
        self.resolve_agent_for_model(agent_id)
            .map(|a| a.model_policy().needs_models_probe(has_saved))
            .unwrap_or(!has_saved)
    }

    /// Legacy wrapper for `needs_models_probe_for`.
    pub fn needs_models_probe(&self, tool: ToolKind, account: Option<&str>) -> bool {
        let Some(agent_id) = AgentId::from_tool_kind(tool, account) else {
            return self.saved_models(tool, account).is_none();
        };
        self.needs_models_probe_for(&agent_id, account)
    }

    /// Record completion of a full/partial model probe through the agent's `AgentModelPolicy`.
    pub fn on_probe_result_for(&self, agent_id: &AgentId, complete: bool) {
        if let Some(agent) = self.resolve_agent_for_model(agent_id) {
            agent.model_policy().on_probe_result(self, complete);
        }
    }

    /// Run an agent's optional single-flight model probe (returns `None` if the agent uses standard probing).
    pub async fn probe_agent_models_once(
        self: &Arc<Self>,
        agent_id: &AgentId,
        account: Option<String>,
        had_cached: bool,
    ) -> Option<Vec<ModelOption>> {
        let agent = self.resolve_agent_for_model(agent_id)?;
        let fut = agent
            .model_policy()
            .probe_models_once(self, account, had_cached)?;
        Some(fut.await)
    }

    /// Update a single model's cached `efforts` in `models.json` keyed directly on `AgentId`.
    pub(super) fn update_agent_model_efforts(
        &self,
        agent_id: &AgentId,
        scope: Option<&str>,
        model_id: &str,
        efforts: &[String],
    ) {
        let mut m = self.tool_models.lock().unwrap();
        let key = models_key_for_agent(agent_id, scope);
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

    /// Update a single model's cached `efforts` in `models.json` when a live session learns them.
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

    /// Save what `agent_id` reported on `scope` (resolved; `None` = system login).
    /// Keyed directly on `&AgentId` without requiring a closed `ToolKind` mapping.
    pub fn remember_agent_models(
        &self,
        agent_id: &AgentId,
        scope: Option<&str>,
        models: &[ModelOption],
    ) -> bool {
        if models.is_empty() {
            return false;
        }
        let agent = self.resolve_agent_for_model(agent_id);
        let mut m = self.tool_models.lock().unwrap();
        let key = models_key_for_agent(agent_id, scope);
        if let Some(previous) = m.get(&key) {
            if agent
                .as_ref()
                .is_some_and(|a| a.model_policy().is_truncated_list(models, previous))
            {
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

    /// Save what the agent reported on `scope` (resolved; `None` = the system login).
    /// Returns false when nothing was saved: an empty list, or a list flagged truncated by `AgentModelPolicy`.
    pub fn remember_models_for(
        &self,
        tool: ToolKind,
        account: Option<&str>,
        models: &[ModelOption],
    ) -> bool {
        if models.is_empty() {
            return false;
        }
        let agent = self.resolve_legacy_agent(tool, account);
        let mut m = self.tool_models.lock().unwrap();
        let key = models_key(tool, account);
        if let Some(previous) = m.get(&key) {
            if agent
                .as_ref()
                .is_some_and(|a| a.model_policy().is_truncated_list(models, previous))
            {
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

    /// Refresh an agent's model catalog via `AgentProbe::probe_models` and update matching sessions.
    pub async fn refresh_agent_models(
        self: &Arc<Self>,
        agent_id: &AgentId,
        probed_scope: Option<String>,
    ) -> Result<Vec<ModelOption>> {
        let settings = self.settings.read().unwrap().clone();
        let agent = self.agents.resolve(agent_id, &settings).ok_or_else(|| {
            if let Some(slug) = agent_id.custom_acp_slug() {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "acp.agentNotFound",
                    format!("Custom ACP agent not found: {slug}"),
                )
                .param("name", slug)
            } else {
                AppError::unsupported(
                    "model.toolHasNoModels",
                    "This agent has no selectable models",
                )
            }
        })?;
        let probe = agent.probe().ok_or_else(|| {
            AppError::unsupported("model.toolHasNoModels", "This agent has no selectable models")
        })?;
        let policy = agent.model_policy();
        let scope = if agent_id.is_custom_acp() {
            policy.cache_scope(self, None)
        } else {
            probed_scope
        };
        let started = std::time::Instant::now();
        let saved = self
            .saved_models_for(agent_id, scope.as_deref())
            .unwrap_or_default();
        let incomplete = |m: &[ModelOption]| m.is_empty() || policy.is_truncated_list(m, &saved);
        let mut probed = probe.probe_models(self, &settings, scope.as_deref()).await?;
        let left = crate::probe::MODELS_BUDGET.saturating_sub(started.elapsed());
        if policy.retry_on_incomplete_probe()
            && incomplete(&probed.models)
            && left >= std::time::Duration::from_secs(20)
        {
            let again = probe.probe_models(self, &settings, scope.as_deref());
            probed = tokio::time::timeout(left, again).await.map_err(|_| {
                AppError::timeout(
                    "model.cursorQueryTimeout",
                    format!("Timed out querying {} models", agent.display_name()),
                )
            })??;
        }
        if probed.models.is_empty() {
            let label = if agent_id.is_custom_acp() {
                agent.display_name().to_string()
            } else {
                agent_id.as_str().to_string()
            };
            return Err(
                AppError::i18n("model.emptyList", format!("{label} returned no models"))
                    .param("tool", label.clone())
                    .param("agent", label)
                    .into(),
            );
        }
        if incomplete(&probed.models) {
            return Err(AppError::i18n(
                "model.cursorIncompleteList",
                format!(
                    "{} returned an incomplete model list ({} vs {} previously); kept previous list, please try again later",
                    agent.display_name(),
                    probed.models.len(),
                    saved.len()
                ),
            )
            .param("count", probed.models.len())
            .param("prev", saved.len())
            .into());
        }
        policy.on_probe_result(self, probed.efforts_complete());
        Ok(self.apply_refreshed_agent_models_with_scope(
            agent_id,
            scope.as_deref(),
            &probed.models,
            probed.authoritative_efforts.as_ref(),
        ))
    }

    /// Apply refreshed models directly by `AgentId` without requiring a closed `ToolKind` variant.
    pub fn apply_refreshed_agent_models_with_scope(
        &self,
        agent_id: &AgentId,
        scope: Option<&str>,
        models: &[ModelOption],
        authoritative_efforts: Option<&HashSet<String>>,
    ) -> Vec<ModelOption> {
        let mut merged = models.to_vec();
        if let Some(inspected) = authoritative_efforts {
            let previous = self.saved_models_for(agent_id, scope).unwrap_or_default();
            for m in &mut merged {
                if !inspected.contains(&m.id) && m.efforts.is_empty() {
                    if let Some(prev) = previous
                        .iter()
                        .find(|p| p.id == m.id && !p.efforts.is_empty())
                    {
                        m.efforts = prev.efforts.clone();
                        if m.default_effort.is_empty() {
                            m.default_effort = prev.default_effort.clone();
                        }
                    }
                }
            }
        }
        self.remember_agent_models(agent_id, scope, &merged);
        let effective = self.saved_or_fallback_for(agent_id, scope);
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in sessions {
            let mut cleared_on = None;
            self.set_info_any(&rt, |i| {
                if i.agent_id().as_ref() != Some(agent_id)
                    || self
                        .agent_model_scope(agent_id, i.account_id.as_deref())
                        .as_deref()
                        != scope
                {
                    return false;
                }
                let model_authoritative = match (
                    authoritative_efforts,
                    i.model.as_deref().filter(|s| !s.is_empty()),
                ) {
                    (Some(inspected), Some(mid)) => inspected.contains(mid),
                    _ => true,
                };
                let next_effort = if model_authoritative {
                    self.sanitize_effort_for_info(i, i.model.as_deref(), i.effort.clone(), &effective)
                } else {
                    i.effort.clone()
                };
                {
                    let mut proc = rt.proc.lock().unwrap();
                    if !proc.models.list.is_empty() {
                        let mut session_list = effective.clone();
                        if let Some(inspected) = authoritative_efforts {
                            for m in &mut session_list {
                                if !inspected.contains(&m.id) && m.efforts.is_empty() {
                                    if let Some(prev) = proc
                                        .models
                                        .list
                                        .iter()
                                        .find(|p| p.id == m.id && !p.efforts.is_empty())
                                    {
                                        m.efforts = prev.efforts.clone();
                                        if m.default_effort.is_empty() {
                                            m.default_effort = prev.default_effort.clone();
                                        }
                                    }
                                }
                            }
                        }
                        proc.models = SessionModels {
                            account: scope.map(str::to_string),
                            list: session_list,
                        };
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

    /// Legacy wrapper delegating `(ToolKind, Option<String>)` to `refresh_agent_models`.
    pub async fn refresh_models(
        self: &Arc<Self>,
        tool: ToolKind,
        probed_account: Option<String>,
    ) -> Result<Vec<ModelOption>> {
        if !tool.has_process() {
            return Err(AppError::unsupported(
                "model.toolHasNoModels",
                "This tool has no selectable models",
            )
            .into());
        }
        let Some(agent_id) = AgentId::from_tool_kind(tool, probed_account.as_deref()) else {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "acp.agentRequired",
                "Missing custom ACP agent ID",
            )
            .into());
        };
        self.refresh_agent_models(&agent_id, probed_account).await
    }

    /// Save a list `probed_account` (already resolved; `None` = the agent has no account) reported, and hand it to
    /// the sessions of `tool` that resolve to that scope now; returns the saved list.
    pub fn apply_refreshed_models(
        &self,
        tool: ToolKind,
        probed_account: Option<&str>,
        models: &[ModelOption],
    ) -> Vec<ModelOption> {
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
                    if let Some(prev) = previous
                        .iter()
                        .find(|p| p.id == m.id && !p.efforts.is_empty())
                    {
                        m.efforts = prev.efforts.clone();
                        if m.default_effort.is_empty() {
                            m.default_effort = prev.default_effort.clone();
                        }
                    }
                }
            }
        }
        self.remember_models_for(tool, probed_account, &merged);
        let effective = self.saved_or_fallback(tool, probed_account);
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in sessions {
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
                let model_authoritative = match (
                    authoritative_efforts,
                    i.model.as_deref().filter(|s| !s.is_empty()),
                ) {
                    (Some(inspected), Some(mid)) => inspected.contains(mid),
                    _ => true,
                };
                let next_effort = if model_authoritative {
                    self.sanitize_effort_for_info(i, i.model.as_deref(), i.effort.clone(), &effective)
                } else {
                    i.effort.clone()
                };
                {
                    let mut proc = rt.proc.lock().unwrap();
                    if !proc.models.list.is_empty() {
                        let mut session_list = effective.clone();
                        if let Some(inspected) = authoritative_efforts {
                            for m in &mut session_list {
                                if !inspected.contains(&m.id) && m.efforts.is_empty() {
                                    if let Some(prev) = proc
                                        .models
                                        .list
                                        .iter()
                                        .find(|p| p.id == m.id && !p.efforts.is_empty())
                                    {
                                        m.efforts = prev.efforts.clone();
                                        if m.default_effort.is_empty() {
                                            m.default_effort = prev.default_effort.clone();
                                        }
                                    }
                                }
                            }
                        }
                        proc.models = SessionModels {
                            account: probed_account.map(str::to_string),
                            list: session_list,
                        };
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

    /// `refresh_models` for the session's agent and scope, answering like `session_models`.
    pub async fn refresh_session_models(self: &Arc<Self>, id: &str) -> Result<Value> {
        let rt = self.get(id)?;
        let (agent_id, tool, account_id, acp_agent_id) = {
            let i = rt.info.lock().unwrap();
            (i.agent_id(), i.tool, i.account_id.clone(), i.acp_agent_id.clone())
        };
        if let Some(ref aid) = agent_id {
            let scope = self.agent_model_scope(aid, account_id.as_deref());
            self.refresh_agent_models(aid, scope).await?;
        } else {
            let scope = self.model_scope(tool, account_id.as_deref(), acp_agent_id.as_deref());
            self.refresh_models(tool, scope).await?;
        }
        let hub = self.clone();
        let id = id.to_string();
        let mut v = tokio::task::spawn_blocking(move || hub.session_models(&id)).await??;
        // Older daemons ignore `refresh` and answer the same shape; this tells the client a refresh happened.
        v["refreshed"] = json!(true);
        Ok(v)
    }

    /// Drop a remembered thinking level when the session's agent doesn't support effort or the selected
    /// model in `models` does not support that effort. Unknown models / empty lists keep it untouched.
    pub(super) fn sanitize_effort_for_info(
        &self,
        info: &SessionInfo,
        model: Option<&str>,
        effort: Option<String>,
        models: &[ModelOption],
    ) -> Option<String> {
        let settings = self.settings.read().unwrap().clone();
        let supports_effort = self
            .agents
            .resolve_session(info, &settings)
            .map(|a| a.model_policy().supports_effort())
            .unwrap_or_else(|| info.agent_id().is_some_and(|id| id.is_custom_acp()));
        sanitize_effort_with_support(supports_effort, model, effort, models)
    }

    /// Same as `sanitize_effort_for_info` given an explicit `AgentId`.
    pub(super) fn sanitize_effort_for_agent(
        &self,
        agent_id: Option<&AgentId>,
        model: Option<&str>,
        effort: Option<String>,
        models: &[ModelOption],
    ) -> Option<String> {
        let Some(aid) = agent_id else {
            return None;
        };
        let settings = self.settings.read().unwrap().clone();
        let supports_effort = self
            .agents
            .resolve(aid, &settings)
            .map(|a| a.model_policy().supports_effort())
            .unwrap_or_else(|| aid.is_custom_acp());
        sanitize_effort_with_support(supports_effort, model, effort, models)
    }
}

/// `grok-4.7[context=256k]` (the old single-string form) -> `grok-4.7`
pub(crate) fn base_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

/// `grok-4.7[context=256k,fast=true]` -> [(context, 256k), (fast, true)]
pub(super) fn legacy_params(model: &str) -> Vec<(String, String)> {
    let Some((_, params)) = model.split_once('[') else {
        return vec![];
    };
    params
        .trim_end_matches(']')
        .split(',')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// Legacy single-string model parameter alias for reasoning/thought-level controls.
pub(super) fn is_effort_alias(id: &str) -> bool {
    matches!(id, "reasoning" | "reasoning_effort" | "effort")
}

/// Look up a model option the same way the picker does: exact id, else resolved model id (preferring non-"default").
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

fn sanitize_effort_with_support(
    supports_effort: bool,
    model: Option<&str>,
    effort: Option<String>,
    models: &[ModelOption],
) -> Option<String> {
    let effort = effort.filter(|e| !e.is_empty())?;
    if !supports_effort {
        return None;
    }
    let Some(opt) = find_model_option(model, models) else {
        return Some(effort);
    };
    opt.efforts.iter().any(|e| e == &effort).then_some(effort)
}
