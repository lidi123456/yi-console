//! xAI Grok Build CLI (`grok`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod dialect;
pub(crate) mod history;
pub(crate) mod probe;
pub(crate) mod stats;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard,
    LoginCommandSpec, SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, perm_spec, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, NativeMemorySource, StandardModelPolicy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "grok";
pub(crate) const BINARY_NAMES: &[&str] = &["grok"];
const BRAND_COLOR: &str = "#71717a";
const STRUCTURED_PERMS: &[&str] = &["default", "acceptEdits", "auto", "plan", "bypass"];
const TERMINAL_PERMS: &[&str] = &["default", "auto", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".grok/skills", ".agents/skills"];

pub struct GrokAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl GrokAgent {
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

impl Default for GrokAgent {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentTerminal for GrokAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec!["--no-leader".into()];
        if let Some(r) = spec
            .resume
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            a.extend(["--resume".into(), r.to_string()]);
        } else if let Some(sid) = spec
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if self.session_exists(sid, spec.data_dir.as_deref()) {
                a.extend(["--resume".into(), sid.to_string()]);
            } else {
                a.extend(["--session-id".into(), sid.to_string()]);
            }
        }
        if let Some(m) = spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            a.extend(["--model".into(), m.to_string()]);
        }
        if let Some(eff) = spec
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            a.extend(["--reasoning-effort".into(), eff.to_string()]);
        }
        match spec.permission_mode.as_str() {
            "auto" => a.extend(["--permission-mode".into(), "auto".into()]),
            "bypass" => a.push("--always-approve".into()),
            _ => {}
        }
        a
    }

    fn pins_session_id(&self) -> bool {
        true
    }
}

impl AgentHistory for GrokAgent {
    fn offline_readable(&self) -> bool {
        true
    }

    fn supports_account_history_copy(&self) -> bool {
        true
    }

    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(crate::history::list_indexed_files(
            ID,
            ctx,
            history::scan_grok_indexed,
        ))
    }

    fn session_exists(&self, external_id: &str, data_dir: Option<&Path>) -> bool {
        history::session_exists(external_id, data_dir)
    }

    fn read_offline(&self, external_id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        history::read_limited(external_id, data_dir, None).map(|(evs, _, _)| evs)
    }

    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        history::read_limited(external_id, None, max_events)
    }

    fn session_file(&self, external_id: &str, data_dir: Option<&Path>) -> Option<PathBuf> {
        history::find_session_updates_file(external_id, data_dir)
    }

    fn has_user_messages(&self, _external_id: &str, file: Option<&Path>) -> bool {
        file.is_some_and(|p| {
            crate::history::file_contains_needle(p, "\"user_message_chunk\"")
                || crate::history::file_contains_needle(p, "\"userMessageChunk\"")
        })
    }
}

impl AgentProbe for GrokAgent {
    fn probe_models<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        settings: &'a DaemonSettings,
        account_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::probe::ModelsProbe>> {
        Box::pin(crate::probe::models_detailed_for_agent(
            hub, self, settings, account_id,
        ))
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
        _settings: &'a DaemonSettings,
        penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        Some(Box::pin(async move {
            let q = probe::probe_quota(penv).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }

    fn test_api_key(&self, cfg: &ApiKeyConfig) -> Option<Result<usize>> {
        Some(accounts::test_api_key(cfg))
    }
}

impl AgentAccountDriver for GrokAgent {
    fn oauth_isolation(&self) -> AccountIsolation {
        AccountIsolation::Isolated
    }

    fn driver_capabilities(&self) -> AccountDriverCapabilities {
        accounts::driver_capabilities()
    }

    fn auth_schema(&self) -> AgentAuthSchema {
        accounts::auth_schema()
    }

    fn resolve_launch(&self, mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
        accounts::resolve_launch(mgr, acc)
    }

    fn host_auth_paths(&self, home_dir: &Path) -> Vec<(String, PathBuf)> {
        accounts::host_auth_paths(home_dir)
    }

    fn parse_host_identity(&self, _mgr: &AccountManager, snap: &SnapshotBundle) -> AccountIdentity {
        accounts::parse_host_identity(snap)
    }

    fn parse_profile_dir_identity(&self, dir: &Path) -> AccountIdentity {
        accounts::parse_profile_dir_identity(dir)
    }

    fn native_env_override_vars(&self) -> &'static [&'static str] {
        accounts::native_env_override_vars()
    }

    fn probe_native_status(
        &self,
        mgr: &AccountManager,
        _agent: &AgentId,
        accounts_list: &[StoredAccount],
        _active_id: Option<&str>,
    ) -> ToolNativeStatus {
        accounts::probe_native_status(mgr, accounts_list)
    }

    fn copy_session_history(
        &self,
        mgr: &AccountManager,
        from_id: Option<&str>,
        src_file: Option<&Path>,
        to_acc: &StoredAccount,
        external_id: &str,
    ) -> Result<bool> {
        accounts::copy_session_history(mgr, from_id, src_file, to_acc, external_id)
    }

    fn preserve_history_on_switch(
        &self,
        mgr: &AccountManager,
        cur: &SessionInfo,
        to_acc: &StoredAccount,
        external_id: &str,
    ) -> bool {
        crate::agents::common::copy_isolated_history_on_switch(
            &self.id,
            mgr,
            cur,
            to_acc,
            external_id,
        )
    }

    fn capture_host(
        &self,
        mgr: &AccountManager,
        _host: &HostLockGuard<'_>,
        agent: &AgentId,
        new_id: &str,
        source: Option<&str>,
    ) -> Result<CapturedAccount> {
        accounts::capture_host(mgr, agent, new_id, source)
    }

    fn discover_exportable_profile_files(
        &self,
        profile_home: &Path,
        auth_kind: AccountAuthKind,
    ) -> Vec<String> {
        accounts::discover_exportable_profile_files(profile_home, auth_kind)
    }

    fn default_login_mode(&self) -> &'static str {
        "device"
    }

    fn login_command(&self, mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command(mode, staging_dir)
    }

    fn has_isolated_login_credentials(&self, staging_dir: &Path) -> bool {
        accounts::has_isolated_login_credentials(staging_dir)
    }
}

impl AgentSkills for GrokAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let grok_home = config_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| history::grok_home_for(host_home));
        vec![
            grok_home.join("skills"),
            host_home.join(".agents").join("skills"),
        ]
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

impl AgentStatsSource for GrokAgent {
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
        stats::collect_local_usage(ctx)
    }
}

impl AiAgent for GrokAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }

    fn display_name(&self) -> &str {
        "Grok"
    }

    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        None
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(STRUCTURED_PERMS, TERMINAL_PERMS),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: true,
            },
            effort: true,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Tokens,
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
            update: update_cap("grok update", &["update"], Some("@xai-official/grok")),
            resume_cli_template: Some("grok --resume {id}".into()),
            handoff_format_hint_key: None,
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, mode: SessionMode) -> &'static [&'static str] {
        match mode {
            SessionMode::Structured => STRUCTURED_PERMS,
            SessionMode::Terminal => TERMINAL_PERMS,
        }
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        vec![home.join(".grok").join("bin"), home.join(".local").join("bin")]
    }

    fn binary_names(&self) -> &'static [&'static str] {
        BINARY_NAMES
    }

    fn native_memory_sources(
        &self,
        project_root: Option<&Path>,
        home: &Path,
    ) -> Vec<NativeMemorySource> {
        let mut out = Vec::new();
        if let Some(root) = project_root {
            out.push(NativeMemorySource {
                source: "grok-rules",
                path: root.join(".grok").join("rules"),
                scope: MemoryScope::Project,
                id_hint: None,
                is_dir: true,
            });
            out.push(NativeMemorySource {
                source: "grok-project",
                path: root.join("AGENTS.md"),
                scope: MemoryScope::Project,
                id_hint: Some("grok-project"),
                is_dir: false,
            });
            out.push(NativeMemorySource {
                source: "grok-claude",
                path: root.join("CLAUDE.md"),
                scope: MemoryScope::Project,
                id_hint: Some("grok-claude"),
                is_dir: false,
            });
            out.push(NativeMemorySource {
                source: "grok-claude-local",
                path: root.join("CLAUDE.local.md"),
                scope: MemoryScope::Project,
                id_hint: Some("grok-claude-local"),
                is_dir: false,
            });
        }
        let grok_home = history::grok_home_for(home);
        out.push(NativeMemorySource {
            source: "grok-global-rules",
            path: grok_home.join("rules"),
            scope: MemoryScope::Global,
            id_hint: None,
            is_dir: true,
        });
        out.push(NativeMemorySource {
            source: "grok-global-agents",
            path: grok_home.join("AGENTS.md"),
            scope: MemoryScope::Global,
            id_hint: Some("grok-global-agents"),
            is_dir: false,
        });
        out.push(NativeMemorySource {
            source: "grok-global-memory",
            path: grok_home.join("memory").join("MEMORY.md"),
            scope: MemoryScope::Global,
            id_hint: Some("grok-global-memory"),
            is_dir: false,
        });
        out
    }

    fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf> {
        resolve_builtin_program(self, settings)
    }

    fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
        let mut info = detect_builtin_info(self, settings);
        info.color = Some(BRAND_COLOR.to_string());
        info.login_hint = Some("grok login --device-auth".into());
        info
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], _extra_args: &mut Vec<String>) -> Vec<Value> {
        inject_acp_mcp(servers)
    }

    fn start_structured(
        &self,
        spec: StartSpec,
        em: Emitter,
        rx: mpsc::UnboundedReceiver<AdapterCmd>,
    ) {
        tokio::spawn(crate::adapters::acp::run_with_dialect(
            spec,
            em,
            rx,
            Box::new(dialect::GrokDialect::new()),
        ));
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

    fn accounts(&self) -> Option<&dyn AgentAccountDriver> {
        Some(self)
    }

    fn skills(&self) -> Option<&dyn AgentSkills> {
        Some(self)
    }

    fn stats(&self) -> Option<&dyn AgentStatsSource> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_spec() -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin(ID)),
            tool: ToolKind::Acp,
            mode: SessionMode::Terminal,
            cwd: PathBuf::from("/tmp"),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: PathBuf::from("grok"),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: None,
            system_notice: false,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 120,
            rows: 40,
            tmux: None,
            session_id: None,
            env: Default::default(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: true,
            acp_bypass_args: vec![],
            acp_bypass_env: Default::default(),
            display_name: "Grok".into(),
            sample_process_tree: false,
        }
    }

    #[test]
    fn grok_capabilities_and_identity() {
        let agent = GrokAgent::new();
        assert_eq!(agent.id().as_str(), "grok");
        assert_eq!(agent.display_name(), "Grok");
        assert!(agent.legacy_tool_kind().is_none());
        let caps = agent.capabilities(&DaemonSettings::default());
        assert!(caps.structured);
        assert!(caps.terminal);
        assert!(caps.effort);
        assert!(caps.mcp);
        assert!(caps.quota);
        assert!(caps.mid_turn_steer.supported);
        assert!(caps.mid_turn_steer.allow_images);
        assert!(caps.history.supported);
        assert!(caps.history.local_listable);
        assert!(caps.history.local_readable);
        assert_eq!(
            caps.permission_modes.terminal,
            vec!["default", "auto", "bypass"]
        );
        assert_eq!(
            agent.terminal().unwrap().tracking_strategy(),
            crate::agents::TerminalTrackingStrategy::None
        );
        assert_eq!(caps.auth_mode, AgentAuthMode::Accounts);
        assert_eq!(caps.resume_cli_template.as_deref(), Some("grok --resume {id}"));
        assert_eq!(
            caps.update.npm_package.as_deref(),
            Some("@xai-official/grok")
        );
    }

    #[test]
    fn grok_terminal_args_cover_modes_resume_model_and_effort() {
        let agent = GrokAgent::new();
        let mut spec = base_spec();
        spec.resume = Some("019e-session-1".into());
        spec.model = Some("grok-4".into());
        spec.effort = Some("high".into());
        spec.permission_mode = "bypass".into();
        let args = agent.interactive_args(&spec);
        assert_eq!(
            args,
            vec![
                "--no-leader",
                "--resume",
                "019e-session-1",
                "--model",
                "grok-4",
                "--reasoning-effort",
                "high",
                "--always-approve",
            ]
        );

        let mut spec_auto = base_spec();
        spec_auto.session_id = Some("019e-new-uuid".into());
        spec_auto.permission_mode = "auto".into();
        let args_auto = agent.interactive_args(&spec_auto);
        assert_eq!(
            args_auto,
            vec![
                "--no-leader",
                "--session-id",
                "019e-new-uuid",
                "--permission-mode",
                "auto",
            ]
        );

        // Unsupported terminal modes (plan / acceptEdits) must not emit ineffective CLI flags.
        let mut spec_plan = base_spec();
        spec_plan.permission_mode = "plan".into();
        assert_eq!(agent.interactive_args(&spec_plan), vec!["--no-leader"]);
    }
}
