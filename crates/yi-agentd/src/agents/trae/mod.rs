//! TRAE (`traecli`) AI Agent implementation.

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
    detect_builtin_info, inject_acp_mcp, is_safe_session_id, perm_spec, resolve_builtin_program,
    update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, LaunchContext, NativeMemorySource, StandardModelPolicy,
    TerminalMatchContext, TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub, RunRef};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "trae";
pub(crate) const BINARY_NAMES: &[&str] = &["traecli"];
const BRAND_COLOR: &str = "#10b981";
const PERMS: &[&str] = &["default", "auto", "plan", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".trae/skills", ".traecli/skills", ".agents/skills"];

pub struct TraeAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl TraeAgent {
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

impl AgentTerminal for TraeAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = Vec::new();
        if let Some(r) = &spec.resume {
            a.extend(["--resume".into(), r.clone()]);
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.extend(["-m".into(), m.clone()]);
        }
        match spec.permission_mode.as_str() {
            "auto" => a.extend(["--permission-mode".into(), "auto".into()]),
            "bypass" => a.extend(["--permission-mode".into(), "bypass_permissions".into()]),
            "plan" => a.extend(["-s".into(), "read-only".into()]),
            _ => {}
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::ProcessOwned
    }

    fn match_terminal_session<'a>(
        &'a self,
        ctx: TerminalMatchContext<'a>,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let cwd = crate::hub::terminal::norm_cwd(&ctx.info.cwd);
            let mine: Vec<RunRef> = ctx
                .own_runs
                .iter()
                .map(|run| RunRef {
                    sid: ctx.info.id.clone(),
                    cwd: cwd.clone(),
                    run: run.clone(),
                })
                .collect();
            let since = ctx.own_runs.iter().map(|r| r.start).min().unwrap_or(0) - 60_000;
            let cands = tokio::task::spawn_blocking(move || history::trae_term_candidates(since))
                .await
                .unwrap_or_default();
            let all: Vec<RunRef> = mine
                .into_iter()
                .chain(ctx.other_runs.iter().cloned())
                .collect();
            let owners = crate::hub::terminal::match_runs_by_start_window(&all, &cands);
            cands
                .into_iter()
                .filter(|c| owners.get(&c.id) == Some(&ctx.info.id))
                .filter(|c| !ctx.taken.contains(&c.id))
                .max_by_key(|c| c.updated)
                .map(|c| c.id)
        })
    }
}

impl AgentHistory for TraeAgent {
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
            history::scan_trae_indexed,
        ))
    }

    fn session_exists(&self, external_id: &str, data_dir: Option<&Path>) -> bool {
        history::session_exists(external_id, data_dir)
    }

    fn read_offline(&self, external_id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        let p = history::find_trae_file(external_id, data_dir)
            .ok_or_else(|| crate::history::session_not_found("TRAE", external_id))?;
        history::read_trae_limited(&p, None).map(|(evs, _)| evs)
    }

    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let p = history::find_trae_file(external_id, None)
            .ok_or_else(|| crate::history::session_not_found("TRAE", external_id))?;
        let sz = std::fs::metadata(&p).ok().map(|m| m.len());
        let (evs, trunc) = history::read_trae_limited(&p, max_events)?;
        Ok((evs, trunc, sz))
    }

    fn session_file(&self, external_id: &str, data_dir: Option<&Path>) -> Option<PathBuf> {
        if !is_safe_session_id(external_id) {
            return None;
        }
        history::find_trae_file(external_id, data_dir)
    }

    fn has_user_messages(&self, _external_id: &str, file: Option<&Path>) -> bool {
        file.is_some_and(|p| {
            crate::history::file_contains_needle(p, "\"user_message\"")
                || crate::history::file_contains_needle(p, "\"UserMessage\"")
        })
    }

    fn clone_truncate_native_history(
        &self,
        hub: &Hub,
        info: &SessionInfo,
        keep_user_turns: usize,
    ) -> Option<String> {
        if let Some(aid) = info.account_id.as_deref().filter(|s| !s.is_empty()) {
            let home = hub.accounts.profile_home(&self.id, aid);
            if home.is_dir() {
                accounts::normalize_profile_layout(&home);
            }
        }
        crate::agents::common::jsonl_rewind::clone_truncated_native_history(
            self,
            crate::agents::common::jsonl_rewind::JsonlRewindFormat::RolloutEvents,
            hub,
            info,
            keep_user_turns,
        )
    }
}

impl AgentProbe for TraeAgent {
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
        Some(Box::pin(probe::probe(settings, penv, false)))
    }

    fn probe_quota_raw<'a>(
        &'a self,
        settings: &'a DaemonSettings,
        penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        Some(Box::pin(probe::probe(settings, penv, true)))
    }
}

impl AgentAccountDriver for TraeAgent {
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

    fn exportable_profile_files(&self, auth_kind: AccountAuthKind) -> &'static [&'static str] {
        accounts::exportable_profile_files(auth_kind)
    }

    fn discover_exportable_profile_files(
        &self,
        profile_home: &Path,
        auth_kind: AccountAuthKind,
    ) -> Vec<String> {
        accounts::discover_exportable_profile_files(profile_home, auth_kind)
    }

    fn verify_before_save(
        &self,
        req: &mut crate::accounts::SaveAccountRequest,
    ) -> Result<Option<Value>> {
        accounts::verify_before_save(req)
    }

    fn default_login_mode(&self) -> &'static str {
        "personal"
    }

    fn prepare_login_staging(&self, staging_dir: &Path) -> Result<()> {
        accounts::prepare_login_staging(staging_dir)
    }

    fn login_command(&self, mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command(mode, staging_dir)
    }

    fn has_isolated_login_credentials(&self, staging_dir: &Path) -> bool {
        accounts::has_isolated_login_credentials(staging_dir)
    }
}

impl AgentSkills for TraeAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(cfg) = config_dir {
            dirs.push(cfg.join("skills"));
        }
        dirs.push(host_home.join(".trae").join("skills"));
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

impl AgentStatsSource for TraeAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        crate::stats::collect_jsonl_roots(&history::trae_roots(), stats::parse_trae, ctx)
    }
}

impl AiAgent for TraeAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }

    fn display_name(&self) -> &str {
        "TRAE"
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
            update: update_cap("traecli update", &["update"], None),
            resume_cli_template: Some("traecli --resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer2".into()),
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, _mode: SessionMode) -> &'static [&'static str] {
        PERMS
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        vec![home.join(".local").join("bin")]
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
                source: "trae-project",
                path: root.join(".trae").join("rules"),
                scope: MemoryScope::Project,
                id_hint: None,
                is_dir: true,
            });
        }
        out.push(NativeMemorySource {
            source: "trae-global",
            path: home.join(".trae").join("AGENTS.md"),
            scope: MemoryScope::Global,
            id_hint: Some("trae-global"),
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
        info.login_hint = Some("traecli login".to_string());
        info
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], _extra_args: &mut Vec<String>) -> Vec<Value> {
        inject_acp_mcp(servers)
    }

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        let mut created = false;
        for var in ["TRAE_HOME", "TRAECLI_HOME"] {
            if let Some(dir) = ctx
                .env
                .get(var)
                .filter(|s| !s.trim().is_empty())
                .map(|d| crate::paths::expand(d))
            {
                let _ = std::fs::create_dir_all(dir);
                created = true;
            }
        }
        if !created {
            if let Some(dir) = ctx.resolved_account.and_then(|r| r.data_dir.clone()) {
                let _ = std::fs::create_dir_all(dir);
            }
        }
        Ok(())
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
            Box::new(dialect::TraeDialect::new()),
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
    use crate::accounts::SaveAccountRequest;
    use serde_json::json;

    #[test]
    fn trae_display_name_and_id_and_verify_before_save_trait() {
        let agent = TraeAgent::new();
        assert_eq!(agent.id().as_str(), "trae");
        assert_eq!(agent.display_name(), "TRAE");

        let mut req = SaveAccountRequest::for_agent(AgentId::builtin(ID));
        req.auth_kind = Some(AccountAuthKind::ApiKey);
        req.api_config = Some(ApiKeyConfig {
            api_key: "pat_123".into(),
            base_url: "no-scheme.example".into(),
            ..Default::default()
        });
        assert!(AgentAccountDriver::verify_before_save(&agent, &mut req).is_err());
    }

    #[test]
    fn trae_export_import_bundle_handles_legacy_cli_auth_and_excludes_pat_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = AccountManager::with_dirs(
            Arc::new(crate::agents::AgentRegistry::new(false)),
            tmp.path().join("base"),
            tmp.path().join("home"),
        );
        let agent_id = AgentId::builtin(ID);
        let driver = TraeAgent::new();

        // 1. Both `auth.json` and `cli/auth.json` -> exports only `auth.json`.
        let both_dir = tmp.path().join("both");
        std::fs::create_dir_all(both_dir.join("cli")).unwrap();
        std::fs::write(both_dir.join("auth.json"), r#"{"trae":{"user_id":"u1"}}"#).unwrap();
        std::fs::write(
            both_dir.join("cli").join("auth.json"),
            r#"{"trae":{"user_id":"u_old"}}"#,
        )
        .unwrap();
        std::fs::write(both_dir.join("traecli.toml"), "cli_auth_credentials_store = \"file\"\n").unwrap();
        let both_files =
            AgentAccountDriver::discover_exportable_profile_files(&driver, &both_dir, AccountAuthKind::Oauth);
        assert_eq!(both_files, vec!["auth.json".to_string(), "traecli.toml".to_string()]);

        // 2. Legacy profile with ONLY `cli/auth.json` -> export_bundle -> import_bundle normalizes to `auth.json`.
        let host_cli = mgr.home_dir().join(".trae").join("cli");
        std::fs::create_dir_all(&host_cli).unwrap();
        std::fs::write(
            host_cli.join("auth.json"),
            r#"{"trae":{"user_email":"export@example.com","user_id":"u_exp","login_method":"trae_personal_browser"}}"#,
        )
        .unwrap();
        let captured = mgr.capture_with_source(&agent_id, Some("Legacy Export"), Some("oauth")).unwrap();
        let src_home = mgr.profile_home(&agent_id, &captured.id);
        // Simulate pre-upgrade layout containing only `cli/auth.json`.
        std::fs::create_dir_all(src_home.join("cli")).unwrap();
        std::fs::rename(src_home.join("auth.json"), src_home.join("cli").join("auth.json")).unwrap();

        let bundle = mgr.export_bundle(&agent_id, &captured.id).unwrap();
        let exported_files = bundle["snapshot"]["profileFiles"].as_object().unwrap();
        assert!(exported_files.contains_key("cli/auth.json"));
        assert!(!exported_files.contains_key("auth.json"));

        let imported = mgr.import_bundle(bundle).unwrap();
        let imp_home = mgr.profile_home(&agent_id, &imported.id);
        assert!(imp_home.join("auth.json").is_file());
        assert!(!imp_home.join("cli").join("auth.json").exists());
        let imp_toml = std::fs::read_to_string(imp_home.join("traecli.toml")).unwrap();
        assert!(imp_toml.contains(r#"cli_auth_credentials_store = "file""#));

        // 3. ApiKey account exports `traecli.toml` and NEVER exports `.yi-pat-fingerprint`.
        let mut pat_req = SaveAccountRequest::for_agent(agent_id.clone());
        pat_req.auth_kind = Some(AccountAuthKind::ApiKey);
        pat_req.label = Some("Corp PAT".into());
        pat_req.api_config = Some(ApiKeyConfig {
            api_key: "pat_export_secret".into(),
            base_url: "https://pat.example".into(),
            ..Default::default()
        });
        let saved_pat = mgr.save(pat_req).unwrap();
        let pat_home = mgr.profile_home(&agent_id, &saved_pat.id);
        assert!(pat_home.join(".yi-pat-fingerprint").is_file());
        let pat_bundle = mgr.export_bundle(&agent_id, &saved_pat.id).unwrap();
        let pat_files = pat_bundle["snapshot"]["profileFiles"].as_object().unwrap();
        assert!(pat_files.contains_key("traecli.toml"));
        assert!(!pat_files.contains_key(".yi-pat-fingerprint"));

        // 4. Encrypted `secrets/traecli_auth.age` and legacy `cli/secrets/traecli_auth.age` export/import.
        let mut fake_age = b"age-encryption.org/v1\n-> scrypt oV9NiMhocIFrb+F0UuSlzQ 18\nyFgNXdFakeRecipientBodyBytes123456789012345\n--- FakeHeaderMacBase64Value1234567890123456789\n".to_vec();
        fake_age.extend(std::iter::repeat_n(0x42u8, 1275));
        let mut empty_age = b"age-encryption.org/v1\n-> scrypt oV9NiMhocIFrb+F0UuSlzQ 18\nyFgNXdFakeRecipientBodyBytes123456789012345\n--- FakeHeaderMacBase64Value1234567890123456789\n".to_vec();
        empty_age.extend(std::iter::repeat_n(0x00u8, 58));

        let age_dir = tmp.path().join("age-only");
        std::fs::create_dir_all(age_dir.join("secrets")).unwrap();
        std::fs::write(age_dir.join("secrets").join("traecli_auth.age"), &fake_age).unwrap();
        std::fs::write(age_dir.join("traecli.toml"), "cli_auth_credentials_store = \"file\"\n").unwrap();
        assert_eq!(
            AgentAccountDriver::discover_exportable_profile_files(&driver, &age_dir, AccountAuthKind::Oauth),
            vec!["secrets/traecli_auth.age".to_string(), "traecli.toml".to_string()]
        );

        // Logged-out empty 58-byte payload age file is NOT exported.
        std::fs::write(age_dir.join("secrets").join("traecli_auth.age"), &empty_age).unwrap();
        assert_eq!(
            AgentAccountDriver::discover_exportable_profile_files(&driver, &age_dir, AccountAuthKind::Oauth),
            vec!["traecli.toml".to_string()]
        );

        // Legacy `cli/secrets/traecli_auth.age` bundle round-trips and normalizes to `secrets/traecli_auth.age`.
        let _ = std::fs::remove_file(host_cli.join("auth.json"));
        std::fs::create_dir_all(host_cli.join("secrets")).unwrap();
        std::fs::write(host_cli.join("secrets").join("traecli_auth.age"), &fake_age).unwrap();
        let cap_age = mgr.capture_with_source(&agent_id, Some("Encrypted TRAE"), Some("oauth")).unwrap();
        let cap_age_home = mgr.profile_home(&agent_id, &cap_age.id);
        std::fs::create_dir_all(cap_age_home.join("cli").join("secrets")).unwrap();
        std::fs::rename(
            cap_age_home.join("secrets").join("traecli_auth.age"),
            cap_age_home.join("cli").join("secrets").join("traecli_auth.age"),
        )
        .unwrap();

        let age_bundle = mgr.export_bundle(&agent_id, &cap_age.id).unwrap();
        let age_exported = age_bundle["snapshot"]["profileFiles"].as_object().unwrap();
        assert!(age_exported.contains_key("cli/secrets/traecli_auth.age"));
        assert!(!age_exported.contains_key("secrets/traecli_auth.age"));

        let age_imported = mgr.import_bundle(age_bundle).unwrap();
        let age_imp_home = mgr.profile_home(&agent_id, &age_imported.id);
        assert!(age_imp_home.join("secrets").join("traecli_auth.age").is_file());
        assert!(!age_imp_home.join("cli").join("secrets").join("traecli_auth.age").exists());
    }

    #[test]
    fn trae_clone_truncate_native_history_normalizes_legacy_cli_sessions_first() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts = Arc::new(crate::accounts::test_manager(
            tmp.path().join("base"),
            tmp.path().join("home"),
        ));
        let hub = Hub::with_accounts(
            crate::store::Store::open_memory().unwrap(),
            DaemonSettings::default(),
            accounts.clone(),
        );
        let agent = TraeAgent::new();
        let acc_id = "legacy-acc-1";
        let profile_home = accounts.profile_home(agent.id(), acc_id);
        let legacy_file = profile_home
            .join("cli")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-old-ext-1.jsonl");
        std::fs::create_dir_all(legacy_file.parent().unwrap()).unwrap();
        let rollout = [
            r#"{"timestamp":"2026-12-18T10:00:00Z","type":"session_meta","payload":{"id":"old-ext-1","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-12-18T10:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"turn 1"}}"#,
            r#"{"timestamp":"2026-12-18T10:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"reply 1"}}"#,
            r#"{"timestamp":"2026-12-18T10:00:03Z","type":"event_msg","payload":{"type":"user_message","message":"turn 2"}}"#,
            r#"{"timestamp":"2026-12-18T10:00:04Z","type":"event_msg","payload":{"type":"agent_message","message":"reply 2"}}"#,
        ]
        .join("\n");
        std::fs::write(&legacy_file, format!("{rollout}\n")).unwrap();

        let info: SessionInfo = serde_json::from_value(json!({
            "id": "s-rewind",
            "agent": "trae",
            "tool": "acp",
            "mode": "structured",
            "cwd": "/repo",
            "title": "Rewind Test",
            "status": "idle",
            "externalId": "old-ext-1",
            "accountId": acc_id,
            "createdAt": 1,
            "updatedAt": 1,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {
                "inputTokens": 0,
                "outputTokens": 0,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0,
                "costUsd": 0.0,
                "credits": 0.0
            }
        }))
        .unwrap();

        let cloned_id = agent
            .clone_truncate_native_history(&hub, &info, 1)
            .expect("should produce cloned rollout");

        // Legacy rollout was migrated out of `cli/sessions/` into `sessions/`,
        // and the new truncated rollout was written directly under `sessions/`.
        assert!(!legacy_file.exists());
        let migrated = profile_home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-old-ext-1.jsonl");
        assert!(migrated.is_file());
        let cloned = history::find_trae_file_in(&profile_home, &cloned_id).unwrap();
        assert!(cloned.starts_with(profile_home.join("sessions")));
        let cloned_raw = std::fs::read_to_string(&cloned).unwrap();
        assert!(cloned_raw.contains("turn 1"));
        assert!(!cloned_raw.contains("turn 2"));
    }
}
