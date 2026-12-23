//! Devin CLI (`devin`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod dialect;
pub(crate) mod history;
pub(crate) mod probe;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard,
    LoginCommandSpec, SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, perm_spec, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentTerminal,
    AiAgent, BoxFuture, NativeMemorySource, StandardModelPolicy, TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "devin";
pub(crate) const BINARY_NAMES: &[&str] = &["devin"];
const BRAND_COLOR: &str = "#0891b2";
const STRUCTURED_PERMS: &[&str] = &["default", "acceptEdits", "auto", "plan", "bypass"];
const TERMINAL_PERMS: &[&str] = &["default", "acceptEdits", "auto", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".devin/skills", ".cognition/skills", ".agents/skills"];

pub struct DevinAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
    /// Last resolved Devin binary path (including custom `DaemonSettings` overrides) so
    /// `on_snapshot_captured` can invoke the configured binary even when not on default PATH.
    last_program: RwLock<Option<PathBuf>>,
}

impl DevinAgent {
    pub fn new() -> Self {
        Self {
            id: AgentId::builtin(ID),
            model_policy: StandardModelPolicy {
                agent: AgentId::builtin(ID),
                effort: true,
            },
            last_program: RwLock::new(None),
        }
    }

    fn remember_program(&self, p: &Path) {
        if let Ok(mut g) = self.last_program.write() {
            *g = Some(p.to_path_buf());
        }
    }

    pub(crate) fn cached_or_default_program(&self) -> Option<PathBuf> {
        if let Ok(g) = self.last_program.read() {
            if let Some(p) = g.as_ref().filter(|p| p.is_file()) {
                return Some(p.clone());
            }
        }
        crate::tools::resolve_agent_binary(ID, BINARY_NAMES, &DaemonSettings::default())
            .map(PathBuf::from)
    }
}

impl AgentTerminal for DevinAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec!["--process-model".into(), "in-process".into()];
        if let Some(r) = spec
            .resume
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            a.extend(["--resume".into(), r.to_string()]);
        }
        if let Some(m) = spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            a.extend(["--model".into(), m.to_string()]);
        }
        match spec.permission_mode.as_str() {
            "acceptEdits" => a.extend(["--permission-mode".into(), "accept-edits".into()]),
            "auto" => a.extend(["--permission-mode".into(), "smart".into()]),
            "bypass" => a.extend(["--permission-mode".into(), "dangerous".into()]),
            "default" => a.extend(["--permission-mode".into(), "normal".into()]),
            _ => {}
        }
        a
    }

    fn pins_session_id(&self) -> bool {
        false
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::NewestInDir
    }
}

impl AgentHistory for DevinAgent {
    fn offline_readable(&self) -> bool {
        false
    }

    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(history::list_history(self, ctx))
    }

    fn session_exists(&self, _external_id: &str, _data_dir: Option<&Path>) -> bool {
        true
    }

    fn read_offline(&self, _external_id: &str, _data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        Err(AppError::unsupported(
            "history.resumeRequiredToView",
            "Resume this session to view history for this tool",
        )
        .into())
    }

    fn session_file(&self, _external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        None
    }
}

impl AgentProbe for DevinAgent {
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
}

impl AgentAccountDriver for DevinAgent {
    fn oauth_isolation(&self) -> AccountIsolation {
        AccountIsolation::HostActive
    }

    fn driver_capabilities(&self) -> AccountDriverCapabilities {
        accounts::driver_capabilities()
    }

    fn keyring_spec(&self) -> Option<&'static crate::keyring::KeyringSpec> {
        None
    }

    fn login_writes_global_keyring(&self) -> bool {
        false
    }

    fn auth_schema(&self) -> AgentAuthSchema {
        accounts::auth_schema()
    }

    fn resolve_launch(&self, _mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
        accounts::resolve_launch(acc)
    }

    fn host_auth_paths(&self, home_dir: &Path) -> Vec<(String, PathBuf)> {
        accounts::host_auth_paths(home_dir)
    }

    fn validate_login_snapshot(&self, snap: &SnapshotBundle) -> Result<()> {
        accounts::validate_snapshot(snap)
    }

    fn validate_host_snapshot_for_activate(&self, snap: &SnapshotBundle) -> Result<()> {
        accounts::validate_snapshot(snap)
    }

    fn is_host_snapshot_saveable(&self, snap: &SnapshotBundle) -> bool {
        accounts::validate_snapshot(snap).is_ok()
    }

    fn on_snapshot_captured(
        &self,
        mgr: &AccountManager,
        snap: &SnapshotBundle,
        home: Option<&Path>,
    ) {
        accounts::on_snapshot_captured(mgr, snap, home, self.cached_or_default_program());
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
        agent: &AgentId,
        accounts_list: &[StoredAccount],
        active_id: Option<&str>,
    ) -> ToolNativeStatus {
        accounts::probe_native_status(mgr, agent, self, accounts_list, active_id)
    }

    fn capture_host(
        &self,
        mgr: &AccountManager,
        host: &HostLockGuard<'_>,
        _agent: &AgentId,
        _new_id: &str,
        source: Option<&str>,
    ) -> Result<CapturedAccount> {
        accounts::capture_host(mgr, host, self, source)
    }

    fn default_login_mode(&self) -> &'static str {
        "manual"
    }

    fn login_command(&self, _mode: &str, _staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command()
    }
}

impl AgentSkills for DevinAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let devin_cfg = config_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| accounts::devin_config_dir_for(host_home));
        let cognition_cfg = accounts::cognition_config_dir_for(host_home);
        vec![
            devin_cfg.join("skills"),
            cognition_cfg.join("skills"),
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

impl AiAgent for DevinAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }

    fn display_name(&self) -> &str {
        "Devin"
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
            mid_turn_steer: SteerCapability::default(),
            effort: true,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: false,
            session_usage_mode: SessionUsageMode::Tokens,
            history: HistoryCapability {
                supported: true,
                local_listable: false,
                local_readable: false,
            },
            compact: CompactCapability {
                hide_user_bubble: false,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("devin update", &["update"], None),
            resume_cli_template: Some("devin --resume {id}".into()),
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
        #[cfg(windows)]
        {
            let mut dirs = Vec::new();
            if let Some(local_appdata) = crate::tools::host_env_var("LOCALAPPDATA") {
                let p = PathBuf::from(local_appdata.trim());
                if p.is_absolute() {
                    dirs.push(p.join("devin").join("cli").join("bin"));
                }
            }
            let fallback = home
                .join("AppData")
                .join("Local")
                .join("devin")
                .join("cli")
                .join("bin");
            if !dirs.contains(&fallback) {
                dirs.push(fallback);
            }
            dirs.push(home.join(".local").join("bin"));
            dirs
        }
        #[cfg(not(windows))]
        {
            vec![home.join(".local").join("bin")]
        }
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
                source: "devin-rules",
                path: root.join(".windsurf").join("rules"),
                scope: MemoryScope::Project,
                id_hint: None,
                is_dir: true,
            });
            out.push(NativeMemorySource {
                source: "devin-project",
                path: root.join("AGENTS.md"),
                scope: MemoryScope::Project,
                id_hint: Some("devin-project"),
                is_dir: false,
            });
            out.push(NativeMemorySource {
                source: "devin-project-local",
                path: root.join("AGENTS.local.md"),
                scope: MemoryScope::Project,
                id_hint: Some("devin-project-local"),
                is_dir: false,
            });
            out.push(NativeMemorySource {
                source: "devin-claude",
                path: root.join("CLAUDE.md"),
                scope: MemoryScope::Project,
                id_hint: Some("devin-claude"),
                is_dir: false,
            });
        }
        out.push(NativeMemorySource {
            source: "devin-global",
            path: home.join(".devin").join("global_rules.md"),
            scope: MemoryScope::Global,
            id_hint: Some("devin-global"),
            is_dir: false,
        });
        out.push(NativeMemorySource {
            source: "devin-windsurf-global",
            path: home.join(".windsurf").join("global_rules.md"),
            scope: MemoryScope::Global,
            id_hint: Some("devin-windsurf-global"),
            is_dir: false,
        });
        out
    }

    fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf> {
        let p = resolve_builtin_program(self, settings)?;
        self.remember_program(&p);
        Ok(p)
    }

    fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
        let mut info = detect_builtin_info(self, settings);
        if let Some(p) = info.path.as_deref() {
            self.remember_program(Path::new(p));
        }
        info.color = Some(BRAND_COLOR.to_string());
        info.login_hint =
            Some("devin auth login --force-manual-token-flow --process-model in-process".into());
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
            Box::new(dialect::DevinDialect::new()),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_args_pass_in_process_and_official_permission_modes() {
        let agent = DevinAgent::new();
        let mut spec = StartSpec {
            agent: Some(AgentId::builtin(ID)),
            tool: ToolKind::Acp,
            mode: SessionMode::Terminal,
            cwd: "/tmp".into(),
            resume: Some("sess-123".into()),
            replay: false,
            replay_skip: 0,
            model: Some("devin-opus".into()),
            effort: None,
            model_config_options: vec![],
            permission_mode: "bypass".into(),
            command: None,
            program: "devin".into(),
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
            cols: 80,
            rows: 24,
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
            display_name: "Devin".into(),
            sample_process_tree: false,
        };
        assert_eq!(
            agent.interactive_args(&spec),
            vec![
                "--process-model",
                "in-process",
                "--resume",
                "sess-123",
                "--model",
                "devin-opus",
                "--permission-mode",
                "dangerous",
            ]
        );

        spec.resume = None;
        spec.model = None;
        spec.permission_mode = "default".into();
        assert_eq!(
            agent.interactive_args(&spec),
            vec!["--process-model", "in-process", "--permission-mode", "normal"]
        );

        spec.permission_mode = "acceptEdits".into();
        assert_eq!(
            agent.interactive_args(&spec),
            vec![
                "--process-model",
                "in-process",
                "--permission-mode",
                "accept-edits"
            ]
        );

        spec.permission_mode = "auto".into();
        assert_eq!(
            agent.interactive_args(&spec),
            vec!["--process-model", "in-process", "--permission-mode", "smart"]
        );
    }

    #[test]
    fn common_install_dirs_match_platform_conventions() {
        let agent = DevinAgent::new();
        let home = PathBuf::from(if cfg!(windows) {
            r"C:\Users\alice"
        } else {
            "/home/alice"
        });
        let dirs = agent.common_install_dirs(&home);
        assert!(dirs.contains(&home.join(".local").join("bin")));
        #[cfg(windows)]
        assert!(dirs.contains(
            &home
                .join("AppData")
                .join("Local")
                .join("devin")
                .join("cli")
                .join("bin")
        ));
    }

    #[test]
    fn skills_and_native_memory_sources_scan_documented_locations() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");

        // Repo skills in all three Devin/Cognition/Agents directories
        for (dir, name) in [
            (".devin/skills/devin-deploy", "devin-deploy"),
            (".cognition/skills/cog-check", "cog-check"),
            (".agents/skills/shared-lint", "shared-lint"),
        ] {
            let p = repo.join(dir);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: test skill\n---\nBody\n"),
            )
            .unwrap();
        }

        // User skills in devin_config_dir, cognition_config_dir, and ~/.agents/skills
        for (base, name) in [
            (accounts::devin_config_dir_for(&home).join("skills"), "user-devin"),
            (accounts::cognition_config_dir_for(&home).join("skills"), "user-cog"),
            (home.join(".agents").join("skills"), "user-agents"),
        ] {
            let p = base.join(name);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: user skill\n---\nBody\n"),
            )
            .unwrap();
        }

        let agent = DevinAgent::new();
        let scanned = agent.scan_local_skills(&repo, None, &home);
        let names: Vec<&str> = scanned.iter().map(|s| s.name.as_str()).collect();
        for expected in [
            "devin-deploy",
            "cog-check",
            "shared-lint",
            "user-devin",
            "user-cog",
            "user-agents",
        ] {
            assert!(
                names.contains(&expected),
                "expected skill {expected} in {names:?}"
            );
        }

        // Native memory sources
        let mem = agent.native_memory_sources(Some(&repo), &home);
        let paths: Vec<PathBuf> = mem.iter().map(|m| m.path.clone()).collect();
        assert!(paths.contains(&repo.join(".windsurf").join("rules")));
        assert!(paths.contains(&repo.join("AGENTS.md")));
        assert!(paths.contains(&repo.join("AGENTS.local.md")));
        assert!(paths.contains(&repo.join("CLAUDE.md")));
        assert!(paths.contains(&home.join(".devin").join("global_rules.md")));
        assert!(paths.contains(&home.join(".windsurf").join("global_rules.md")));
        assert!(mem
            .iter()
            .find(|m| m.source == "devin-rules")
            .unwrap()
            .is_dir);
    }
}
