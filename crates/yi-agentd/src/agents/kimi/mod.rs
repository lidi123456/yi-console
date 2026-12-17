//! Kimi Code CLI (`kimi`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod dialect;
pub(crate) mod history;
pub(crate) mod probe;
pub(crate) mod stats;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard,
    LoginCommandSpec, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, perm_spec, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, NativeMemorySource, StandardModelPolicy,
    TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "kimi";
pub(crate) const BINARY_NAMES: &[&str] = &["kimi"];
const BRAND_COLOR: &str = "#0ea5e9";
const PERMS: &[&str] = &["default", "acceptEdits", "plan", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".kimi-code/skills", ".kimi/skills", ".agents/skills"];

pub struct KimiAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl KimiAgent {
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

impl AgentTerminal for KimiAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = Vec::new();
        if let Some(r) = &spec.resume {
            a.extend(["--session".into(), r.clone()]);
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.extend(["--model".into(), m.clone()]);
        }
        match spec.permission_mode.as_str() {
            "acceptEdits" => a.push("--yolo".into()),
            "plan" => a.push("--plan".into()),
            "bypass" => a.push("--auto".into()),
            _ => {}
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::NewestInDir
    }
}

impl AgentHistory for KimiAgent {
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
            history::scan_kimi_indexed,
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
        history::find_session_wire(external_id, data_dir)
    }

    fn has_user_messages(&self, _external_id: &str, file: Option<&Path>) -> bool {
        file.is_some_and(|p| {
            crate::history::file_contains_needle(p, "\"role\":\"user\"")
                || crate::history::file_contains_needle(p, "\"role\": \"user\"")
                || crate::history::file_contains_needle(p, "\"TurnBegin\"")
        })
    }
}

impl AgentProbe for KimiAgent {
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
}

impl AgentAccountDriver for KimiAgent {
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

    fn parse_host_identity(
        &self,
        _mgr: &AccountManager,
        snap: &crate::accounts::SnapshotBundle,
    ) -> AccountIdentity {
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

    fn on_profile_saved(
        &self,
        _mgr: &AccountManager,
        acc: &StoredAccount,
        profile_home: &Path,
        _is_import: bool,
    ) -> Result<()> {
        accounts::on_profile_saved(acc, profile_home)
    }

    fn discover_exportable_profile_files(
        &self,
        profile_home: &Path,
        auth_kind: AccountAuthKind,
    ) -> Vec<String> {
        accounts::discover_exportable_profile_files(profile_home, auth_kind)
    }

    fn default_login_mode(&self) -> &'static str {
        "device-cn"
    }

    fn login_command(&self, mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command(mode, staging_dir)
    }

    fn has_isolated_login_credentials(&self, staging_dir: &Path) -> bool {
        accounts::has_isolated_login_credentials(staging_dir)
    }
}

impl AgentSkills for KimiAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(cfg) = config_dir {
            dirs.push(cfg.join("skills"));
        }
        dirs.push(host_home.join(".kimi-code").join("skills"));
        dirs.push(host_home.join(".kimi").join("skills"));
        dirs.push(host_home.join(".agents").join("skills"));
        dirs
    }

    fn skill_config_dir(&self, accounts: &AccountManager, eff_acc: Option<&str>) -> Option<PathBuf> {
        eff_acc.map(|aid| accounts.profile_home(&self.id, aid))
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

impl AgentStatsSource for KimiAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        stats::collect_usage(ctx)
    }
}

impl AiAgent for KimiAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }

    fn display_name(&self) -> &str {
        "Kimi Code"
    }

    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        None
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS, PERMS),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability::default(),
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
            update: update_cap("kimi upgrade --yes", &["upgrade", "--yes"], None),
            resume_cli_template: Some("kimi --session {id}".into()),
            handoff_format_hint_key: Some("jsonlKimiWire".into()),
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, _mode: SessionMode) -> &'static [&'static str] {
        PERMS
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        vec![home.join(".kimi-code").join("bin"), home.join(".local").join("bin")]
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
                source: "kimi-project-dotdir",
                path: root.join(".kimi-code").join("AGENTS.md"),
                scope: MemoryScope::Project,
                id_hint: Some("kimi-project-agents"),
                is_dir: false,
            });
            out.push(NativeMemorySource {
                source: "kimi-project",
                path: root.join("AGENTS.md"),
                scope: MemoryScope::Project,
                id_hint: Some("kimi-project"),
                is_dir: false,
            });
        }
        out.push(NativeMemorySource {
            source: "kimi-global",
            path: home.join(".kimi-code").join("AGENTS.md"),
            scope: MemoryScope::Global,
            id_hint: Some("kimi-global"),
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
        info.login_hint = Some("kimi login".to_string());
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
            Box::new(dialect::KimiDialect::new()),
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
