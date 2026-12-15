//! Pi coding agent (`pi`) AI Agent implementation.

pub mod adapter;
pub(crate) mod history;
pub(crate) mod probe;
pub(crate) mod provider_auth;
pub(crate) mod stats;

use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, is_safe_session_id, perm_spec,
    prepare_pinned_terminal_session, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentHistory, AgentModelPolicy, AgentProbe, AgentProviderAuth, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, LaunchContext, StandardModelPolicy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "pi";
pub(crate) const BINARY_NAMES: &[&str] = &["pi"];
const PERMS_STRUCTURED: &[&str] = &["default", "acceptEdits", "plan", "bypass"];
const PERMS_TERMINAL: &[&str] = &["default", "plan"];
const REPO_SKILL_DIRS: &[&str] = &[".pi/skills", ".agents/skills"];

pub struct PiAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl PiAgent {
    pub fn new() -> Self {
        Self {
            id: AgentId::builtin(ID),
            model_policy: StandardModelPolicy {
                agent: AgentId::builtin(ID),
                effort: true,
            },
        }
    }
}

impl AgentHistory for PiAgent {
    fn offline_readable(&self) -> bool {
        true
    }
    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(crate::history::list_indexed_files(
            ID,
            ctx,
            history::scan_pi_indexed,
        ))
    }
    fn session_exists(&self, external_id: &str, _data_dir: Option<&Path>) -> bool {
        history::find_pi_file(external_id).is_some()
    }
    fn read_offline(&self, external_id: &str, _data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        self.read_limited(external_id, None).map(|(evs, _, _)| evs)
    }
    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let p = history::find_pi_file(external_id)
            .ok_or_else(|| crate::history::session_not_found("Pi", external_id))?;
        let size = std::fs::metadata(&p).ok().map(|m| m.len());
        let (evs, truncated) = history::read_pi_limited(&p, max_events)?;
        Ok((evs, truncated, size))
    }
    fn session_file(&self, external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        if !is_safe_session_id(external_id) {
            return None;
        }
        history::find_pi_file(external_id)
    }
    fn has_user_messages(&self, external_id: &str, _file: Option<&Path>) -> bool {
        self.read_offline(external_id, None)
            .map(|evs| evs.iter().any(|e| matches!(e, EventBody::UserMessage { .. })))
            .unwrap_or(false)
    }
}

impl AgentProbe for PiAgent {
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
        Some(Box::pin(probe::pi_models(settings, penv)))
    }

    fn probe_quota_raw<'a>(
        &'a self,
        settings: &'a DaemonSettings,
        _penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        Some(Box::pin(async move {
            let q = probe::pi_account(settings).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }
}

impl AgentSkills for PiAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Ok(agent_dir) = std::env::var("PI_CODING_AGENT_DIR") {
            if !agent_dir.trim().is_empty() {
                dirs.push(PathBuf::from(agent_dir).join("skills"));
            }
        }
        dirs.push(host_home.join(".pi").join("agent").join("skills"));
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

impl AgentTerminal for PiAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![];
        if let Some(r) = &spec.resume {
            if let Some(path) = history::find_pi_file(r) {
                a.extend(["--session".into(), path.to_string_lossy().into_owned()]);
            } else {
                a.extend(["--session".into(), r.clone()]);
            }
        } else if let Some(id) = &spec.session_id {
            a.extend(["--session-id".into(), id.clone()]);
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.extend(["--model".into(), m.clone()]);
        }
        if let Some(e) = spec.effort.as_ref().filter(|e| !e.is_empty()) {
            a.extend(["--thinking".into(), e.clone()]);
        }
        if spec.permission_mode == "plan" {
            a.extend(["--tools".into(), "read,grep,find,ls".into()]);
        }
        a
    }

    fn pins_session_id(&self) -> bool {
        true
    }
}

impl AgentProviderAuth for PiAgent {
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

impl AgentStatsSource for PiAgent {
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
        crate::stats::collect_jsonl_roots(
            &[history::pi_sessions_root()],
            stats::parse_pi,
            ctx,
        )
    }
}

impl AiAgent for PiAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "Pi"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Pi)
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS_STRUCTURED, PERMS_TERMINAL),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: true,
            },
            effort: true,
            model_config: false,
            native_fork: true,
            mcp: true,
            auth_mode: AgentAuthMode::ProviderAuth,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: yi_proto::SessionUsageMode::Tokens,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: true,
            },
            compact: CompactCapability {
                hide_user_bubble: true,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("pi update", &["update"], Some("@earendil-works/pi-coding-agent")),
            resume_cli_template: Some("pi --session {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer5".into()),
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
            let mut dirs = vec![home.join(".pi").join("bin")];
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                if !local.is_empty() {
                    dirs.push(PathBuf::from(local).join("pi").join("bin"));
                }
            }
            dirs
        } else {
            vec![home.join(".pi/bin")]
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

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        prepare_pinned_terminal_session(ctx, self);
        Ok(())
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::pi::run(spec, em, rx));
    }

    fn model_policy(&self) -> &dyn AgentModelPolicy {
        &self.model_policy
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
