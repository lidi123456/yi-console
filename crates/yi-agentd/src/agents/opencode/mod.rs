//! OpenCode CLI (`opencode`) AI Agent implementation.
//!
//! Owns its per-model effort sweep coordination state (`efforts_swept`, `models_attempted`,
//! `models_probing`, `probe_lock`) privately instead of leaking fields onto `Hub`.

pub(crate) mod probe;
pub(crate) mod history;
pub(crate) mod provider_auth;
pub(crate) mod stats;

use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, perm_spec, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentHistory, AgentModelPolicy, AgentProbe, AgentProviderAuth, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub, SessionRt};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "opencode";
pub(crate) const BINARY_NAMES: &[&str] = &["opencode"];
const PERMS_STRUCTURED: &[&str] = &["default", "acceptEdits", "plan", "bypass"];
const PERMS_TERMINAL: &[&str] = &["default", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".opencode/skills", ".claude/skills", ".agents/skills"];
pub(crate) const META_EFFORTS_SWEPT: &str = "opencode_efforts_swept";

pub struct OpencodeAgent {
    id: AgentId,
    model_policy: Arc<OpencodeModelPolicy>,
}

impl OpencodeAgent {
    pub fn new(efforts_swept: bool) -> Self {
        Self {
            id: AgentId::builtin(ID),
            model_policy: Arc::new(OpencodeModelPolicy {
                agent_id: AgentId::builtin(ID),
                efforts_swept: AtomicBool::new(efforts_swept),
                models_attempted: AtomicBool::new(false),
                models_probing: Arc::new(AtomicBool::new(false)),
                probe_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }
}

struct ProbingGuard(Arc<AtomicBool>);

impl Drop for ProbingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct OpencodeModelPolicy {
    agent_id: AgentId,
    efforts_swept: AtomicBool,
    models_attempted: AtomicBool,
    models_probing: Arc<AtomicBool>,
    probe_lock: tokio::sync::Mutex<()>,
}

impl OpencodeModelPolicy {
    fn needs_sweep(&self) -> bool {
        !self.efforts_swept.load(Ordering::Acquire) && !self.models_attempted.load(Ordering::Acquire)
    }

    fn record_probe_result(&self, hub: &Hub, complete: bool) {
        self.models_attempted.store(true, Ordering::Release);
        if complete {
            self.efforts_swept.store(true, Ordering::Release);
            let _ = hub.store.meta_set(META_EFFORTS_SWEPT, "1");
        }
    }

    async fn run_probe_once(&self, hub: &Arc<Hub>, account: Option<String>, had_cached: bool) -> Vec<ModelOption> {
        let _guard = self.probe_lock.lock().await;
        let has_saved = hub.saved_models(ToolKind::Opencode, account.as_deref()).is_some();
        if !self.needs_models_probe(has_saved) {
            return hub.saved_or_fallback(ToolKind::Opencode, account.as_deref());
        }
        let settings = hub.settings.read().unwrap().clone();
        let probe_res = match hub.agents.builtin(&self.agent_id).cloned() {
            Some(agent) => {
                crate::probe::models_detailed_for_agent(hub, agent.as_ref(), &settings, account.as_deref()).await
            }
            None => Err(anyhow::anyhow!("opencode agent not registered")),
        };
        match probe_res {
            Ok(res) if !res.models.is_empty() => {
                let complete = res.efforts_complete();
                self.record_probe_result(hub, complete);
                hub.apply_refreshed_models_with_scope(
                    ToolKind::Opencode,
                    account.as_deref(),
                    &res.models,
                    res.authoritative_efforts.as_ref(),
                )
            }
            Ok(_) => {
                if had_cached || hub.saved_models(ToolKind::Opencode, account.as_deref()).is_some() {
                    self.record_probe_result(hub, false);
                }
                hub.saved_or_fallback(ToolKind::Opencode, account.as_deref())
            }
            Err(e) => {
                if had_cached || hub.saved_models(ToolKind::Opencode, account.as_deref()).is_some() {
                    self.record_probe_result(hub, false);
                }
                crate::warn!("refreshing OpenCode model efforts failed: {e}");
                hub.saved_or_fallback(ToolKind::Opencode, account.as_deref())
            }
        }
    }
}

impl AgentModelPolicy for OpencodeModelPolicy {
    fn scope_agent_id(&self) -> Option<&AgentId> {
        Some(&self.agent_id)
    }

    fn supports_effort(&self) -> bool {
        true
    }

    fn needs_models_probe(&self, has_saved: bool) -> bool {
        !has_saved || self.needs_sweep()
    }

    fn on_probe_result(&self, hub: &Hub, complete: bool) {
        self.record_probe_result(hub, complete);
    }

    fn on_session_models_open(
        &self,
        hub: &Arc<Hub>,
        _rt: &Arc<SessionRt>,
        info: &SessionInfo,
        models: &[ModelOption],
    ) {
        if info.mode != SessionMode::Structured || models.is_empty() || !self.needs_sweep() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .models_probing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let probing_guard = ProbingGuard(self.models_probing.clone());
        let hub = hub.clone();
        let account = hub.model_account(ToolKind::Opencode, info.account_id.as_deref());
        let agent_id = AgentId::builtin(ID);
        handle.spawn(async move {
            let _guard = probing_guard;
            let settings = hub.settings.read().unwrap().clone();
            if let Some(agent) = hub.agents.resolve(&agent_id, &settings) {
                if let Some(fut) = agent.model_policy().probe_models_once(&hub, account, true) {
                    let _ = fut.await;
                }
            }
        });
    }

    fn probe_models_once<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        account: Option<String>,
        had_cached: bool,
    ) -> Option<BoxFuture<'a, Vec<ModelOption>>> {
        Some(Box::pin(async move {
            self.run_probe_once(hub, account, had_cached).await
        }))
    }

    #[cfg(test)]
    fn reset_test_state(&self) {
        self.efforts_swept.store(false, Ordering::Release);
        self.models_attempted.store(false, Ordering::Release);
        self.models_probing.store(false, Ordering::Release);
    }
}

impl AgentHistory for OpencodeAgent {
    fn offline_readable(&self) -> bool {
        true
    }
    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async move {
            let mut contrib = crate::history::HistoryListContribution::default();
            if let Some(db_path) = crate::adapters::acp::opencode::opencode_db_path() {
                let since = ctx.opts.since_ms;
                let entries = tokio::task::spawn_blocking(move || history::list_opencode_db(&db_path, since))
                    .await
                    .unwrap_or_default();
                contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
            } else if !ctx.opts.local_only {
                if let Ok(p) = self.resolve_program(ctx.settings) {
                    let account_key = "default".to_string();
                    let probe_args = crate::adapters::acp::AcpDialect::probe_args(
                        &crate::adapters::acp::OpencodeDialect::new(),
                    );
                    if let Ok(entries) = crate::history::list_acp_singleflight(
                        &self.id,
                        &account_key,
                        &p,
                        &probe_args,
                        &Default::default(),
                        &[],
                        None,
                        ctx.store,
                    )
                    .await
                    {
                        contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
                    }
                }
            }
            contrib
        })
    }
    fn session_exists(&self, _external_id: &str, _data_dir: Option<&Path>) -> bool {
        true
    }
    fn read_offline(&self, external_id: &str, _data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        self.read_limited(external_id, None).map(|(evs, _, _)| evs)
    }
    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let db = crate::adapters::acp::opencode::opencode_db_path()
            .ok_or_else(|| crate::history::session_not_found("OpenCode", external_id))?;
        let size = std::fs::metadata(&db).ok().map(|m| m.len());
        let (evs, truncated) = history::read_opencode_db_limited(&db, external_id, max_events)?;
        Ok((evs, truncated, size))
    }
    fn session_file(&self, _external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        None
    }
    fn has_user_messages(&self, external_id: &str, _file: Option<&Path>) -> bool {
        self.read_offline(external_id, None)
            .map(|evs| evs.iter().any(|e| matches!(e, EventBody::UserMessage { .. })))
            .unwrap_or(false)
    }
}

impl AgentProbe for OpencodeAgent {
    fn probe_models<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        settings: &'a DaemonSettings,
        account_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::probe::ModelsProbe>> {
        Box::pin(crate::probe::models_detailed_for_agent(hub, self, settings, account_id))
    }

    fn probe_models_raw<'a>(
        &'a self,
        settings: &'a DaemonSettings,
        penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        Some(Box::pin(probe::probe_models(settings, penv)))
    }

    fn probe_quota_raw<'a>(
        &'a self,
        settings: &'a DaemonSettings,
        _penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        Some(Box::pin(async move {
            let q = probe::opencode_account(settings).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }
}

impl AgentSkills for OpencodeAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Ok(cfg) = std::env::var("OPENCODE_CONFIG_DIR") {
            if !cfg.trim().is_empty() {
                dirs.push(PathBuf::from(cfg).join("skills"));
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                dirs.push(PathBuf::from(xdg).join("opencode").join("skills"));
            }
        }
        dirs.push(host_home.join(".config").join("opencode").join("skills"));
        dirs.push(host_home.join(".agents").join("skills"));
        dirs
    }

    fn classify_commands(
        &self,
        cmds: &mut [SlashCommand],
        cwd: &Path,
        config_dir: Option<&Path>,
        host_home: &Path,
    ) {
        let local = self.scan_local_skills(cwd, config_dir, host_home);
        crate::skills::classify_commands_with_skills(cmds, &local, None);
    }

    fn scan_local_skills(
        &self,
        cwd: &Path,
        config_dir: Option<&Path>,
        host_home: &Path,
    ) -> Vec<crate::skills::LocalSkill> {
        let user_dirs = self.user_skill_dirs(config_dir, host_home);
        crate::skills::scan_skill_dirs(REPO_SKILL_DIRS, &user_dirs, cwd, host_home)
    }
}

impl AgentTerminal for OpencodeAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![];
        if let Some(r) = &spec.resume {
            a.extend(["--session".into(), r.clone()]);
        }
        if spec.permission_mode == "bypass" {
            a.push("--auto".into());
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::NewestInDir
    }
}

impl AgentProviderAuth for OpencodeAgent {
    fn summary_counts(&self) -> (usize, Option<String>) {
        provider_auth::summary_counts()
    }

    fn list(
        &self,
        logins: Vec<yi_proto::AccountLoginUpdate>,
    ) -> Result<yi_proto::ProviderAuthSummary> {
        provider_auth::list(logins)
    }

    fn save_key(
        &self,
        settings: &DaemonSettings,
        provider_id: &str,
        api_key: &str,
        label: Option<&str>,
        active: bool,
    ) -> Result<()> {
        provider_auth::save_key(settings, provider_id, api_key, label, active)
    }

    fn switch_credential(
        &self,
        settings: &DaemonSettings,
        provider_id: &str,
        credential_id: &str,
    ) -> Result<()> {
        provider_auth::switch_credential(settings, provider_id, credential_id)
    }

    fn remove_credential(
        &self,
        settings: &DaemonSettings,
        provider_id: &str,
        credential_id: &str,
    ) -> Result<()> {
        provider_auth::remove_credential(settings, provider_id, credential_id)
    }

    fn export_credentials(
        &self,
        settings: &DaemonSettings,
        provider_id: Option<&str>,
    ) -> Result<String> {
        provider_auth::export_credentials(settings, provider_id)
    }

    fn import_credentials(&self, settings: &DaemonSettings, bundle: &str) -> Result<usize> {
        provider_auth::import_credentials(settings, bundle)
    }

    fn prepare_login(
        &self,
        provider_id: &str,
        method: &str,
        answers: &std::collections::BTreeMap<String, String>,
    ) -> Result<crate::provider_auth::ProviderLoginLaunch> {
        provider_auth::prepare_login(provider_id, method, answers)
    }

    fn inspect_login_line(
        &self,
        clean: &str,
        low: &str,
        has_code: bool,
    ) -> crate::provider_auth::LoginOutputAction {
        provider_auth::inspect_login_line(clean, low, has_code)
    }
}

impl AgentStatsSource for OpencodeAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn records_usd_cost_in_local_logs(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        let db = crate::adapters::acp::opencode::opencode_db_path();
        stats::collect_usage(db.as_deref(), ctx)
    }
}

impl AiAgent for OpencodeAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "OpenCode"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Opencode)
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS_STRUCTURED, PERMS_TERMINAL),
            bypass_restart: BypassRestartPolicy::OnToggle,
            mid_turn_steer: SteerCapability::default(),
            effort: true,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::ProviderAuth,
            provider_multi_credential: true,
            quota: true,
            session_usage_mode: yi_proto::SessionUsageMode::Tokens,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: true,
            },
            compact: CompactCapability {
                hide_user_bubble: false,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("opencode upgrade", &["upgrade"], Some("@opencode/cli")),
            resume_cli_template: Some("opencode -s {id}".into()),
            handoff_format_hint_key: None,
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, mode: SessionMode) -> &'static [&'static str] {
        match mode {
            SessionMode::Structured => PERMS_STRUCTURED,
            SessionMode::Terminal => PERMS_TERMINAL,
        }
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        if cfg!(windows) {
            let mut dirs = vec![home.join(".opencode").join("bin")];
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                if !local.is_empty() {
                    dirs.push(PathBuf::from(local).join("opencode"));
                }
            }
            dirs
        } else {
            vec![home.join(".opencode/bin")]
        }
    }

    fn binary_names(&self) -> &'static [&'static str] {
        BINARY_NAMES
    }

    fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf> {
        resolve_builtin_program(self, settings)
    }

    fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
        detect_builtin_info(self, settings)
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], _extra_args: &mut Vec<String>) -> Vec<Value> {
        inject_acp_mcp(servers)
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::acp::run_with_dialect(
            spec,
            em,
            rx,
            Box::new(crate::adapters::acp::OpencodeDialect::new()),
        ));
    }

    fn model_policy(&self) -> &dyn AgentModelPolicy {
        self.model_policy.as_ref()
    }

    fn terminal(&self) -> Option<&dyn AgentTerminal> {
        Some(self)
    }
    fn history(&self) -> Option<&dyn AgentHistory> {
        Some(self)
    }
    fn probe(&self) -> Option<&dyn AgentProbe> {
        Some(self)
    }
    fn provider_auth(&self) -> Option<&dyn AgentProviderAuth> {
        Some(self)
    }
    fn skills(&self) -> Option<&dyn AgentSkills> {
        Some(self)
    }
    fn stats(&self) -> Option<&dyn AgentStatsSource> {
        Some(self)
    }
}
