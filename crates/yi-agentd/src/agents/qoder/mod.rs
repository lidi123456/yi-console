//! Qoder CLI (`qodercli`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod history;
pub(crate) mod probe;
pub(crate) mod stats;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard,
    LoginCommandSpec, StoredAccount,
};
use crate::adapters::{qoder_tasks, AdapterCmd, StartSpec};
use crate::agents::common::{
    copy_isolated_history_on_switch, detect_builtin_info, inject_acp_mcp, is_safe_session_id,
    perm_spec, prepare_pinned_terminal_session, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, LaunchContext, StandardModelPolicy,
};
use crate::hub::{Emitter, Hub, SessionRt};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "qoder";
pub(crate) const BINARY_NAMES: &[&str] = &["qodercli"];
const PERMS: &[&str] = &["default", "acceptEdits", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".qoder/skills", ".agents/skills"];

pub struct QoderAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl QoderAgent {
    pub fn new() -> Self {
        Self {
            id: AgentId::builtin(ID),
            model_policy: StandardModelPolicy {
                agent: AgentId::builtin(ID),
                effort: false,
            },
        }
    }
}

fn auth_schema() -> AgentAuthSchema {
    AgentAuthSchema {
        oauth_label_key: "authOauth".into(),
        api_key_label_key: "authApiKey".into(),
        isolation_chip_key: None,
        login_flows: vec![AgentLoginFlowSpec {
            id: "oauth".into(),
            mode: None,
            dialog_kind: LoginDialogKind::Link,
            title_key: "optLoginQoder".into(),
            subtitle_key: Some("optLoginQoderSub".into()),
            icon: "key".into(),
            local_only: false,
            terminal_command: None,
            terminal_title_key: None,
            terminal_step_key: None,
            terminal_note_key: None,
        }],
        relogin_mode: None,
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("QODER_PERSONAL_ACCESS_TOKEN".into()),
                label: Some("Personal Access Token".into()),
                title_key: None,
                placeholder: None,
                advanced: false,
            },
            base_url: None,
            model: None,
            auth_token: None,
            supports_provider: false,
            key_only: true,
            hint_key: None,
            name_title_key: None,
            add_title_key: Some("optApiKeyQoder".into()),
            add_subtitle_key: None,
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

impl AgentHistory for QoderAgent {
    fn offline_readable(&self) -> bool {
        true
    }
    fn offline_readable_on_mode_switch(&self) -> bool {
        false
    }
    fn supports_account_history_copy(&self) -> bool {
        true
    }
    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async move {
            if self.resolve_program(ctx.settings).is_err() {
                return crate::history::HistoryListContribution::default();
            }
            crate::history::list_indexed_files(
                ID,
                ctx,
                history::scan_qoder_indexed,
            )
            .await
        })
    }
    fn session_exists(&self, external_id: &str, data_dir: Option<&Path>) -> bool {
        match data_dir {
            Some(dir) => crate::history::find_projects_file_in(&dir.join("projects"), external_id).is_some(),
            None => history::find_qoder_file(external_id).is_some(),
        }
    }
    fn read_offline(&self, external_id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        let p = self
            .session_file(external_id, data_dir)
            .ok_or_else(|| crate::history::session_not_found("Qoder", external_id))?;
        history::read_qoder_limited(&p, None).map(|(evs, _)| evs)
    }
    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let p = history::find_qoder_file(external_id)
            .ok_or_else(|| crate::history::session_not_found("Qoder", external_id))?;
        let size = std::fs::metadata(&p).ok().map(|m| m.len());
        let (evs, truncated) = history::read_qoder_limited(&p, max_events)?;
        Ok((evs, truncated, size))
    }
    fn session_file(&self, external_id: &str, data_dir: Option<&Path>) -> Option<PathBuf> {
        if !is_safe_session_id(external_id) {
            return None;
        }
        if let Some(dir) = data_dir {
            if let Some(p) = crate::history::find_projects_file_in(&dir.join("projects"), external_id) {
                return Some(p);
            }
        }
        history::find_qoder_file(external_id)
    }
    fn has_user_messages(&self, external_id: &str, _file: Option<&Path>) -> bool {
        self.read_offline(external_id, None)
            .map(|evs| evs.iter().any(|e| matches!(e, EventBody::UserMessage { .. })))
            .unwrap_or(false)
    }
    fn clone_truncate_native_history(
        &self,
        hub: &Hub,
        info: &SessionInfo,
        keep_user_turns: usize,
    ) -> Option<String> {
        crate::agents::common::jsonl_rewind::clone_truncated_native_history(
            self,
            crate::agents::common::jsonl_rewind::JsonlRewindFormat::ProjectMessages,
            hub,
            info,
            keep_user_turns,
        )
    }
}

impl AgentProbe for QoderAgent {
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
        penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        if penv.auth_kind == Some(AccountAuthKind::ApiKey) {
            let q = crate::probe::api_key_quota(self.id.as_str(), penv);
            return Some(Box::pin(async move {
                Ok(crate::probe::Probe {
                    quota: Some(q),
                    ..Default::default()
                })
            }));
        }
        Some(Box::pin(async move {
            let q = probe::qoder_account(settings, penv).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }
}

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["qoder"],
    known_pairs: &[("qoder", "default"), ("qodercli", "default")],
    scoped_services: &[],
};

impl AgentAccountDriver for QoderAgent {
    fn oauth_isolation(&self) -> AccountIsolation {
        AccountIsolation::Isolated
    }

    fn driver_capabilities(&self) -> AccountDriverCapabilities {
        accounts::driver_capabilities()
    }

    fn keyring_spec(&self) -> Option<&'static crate::keyring::KeyringSpec> {
        Some(&KEYRING_SPEC)
    }

    fn auth_schema(&self) -> AgentAuthSchema {
        auth_schema()
    }

    fn resolve_launch(&self, mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
        accounts::resolve_launch(mgr, acc)
    }

    fn host_auth_paths(&self, home_dir: &Path) -> Vec<(String, PathBuf)> {
        accounts::host_auth_paths(home_dir)
    }

    fn capture_host(
        &self,
        mgr: &AccountManager,
        _host: &HostLockGuard<'_>,
        agent: &AgentId,
        new_id: &str,
        _source: Option<&str>,
    ) -> Result<CapturedAccount> {
        accounts::capture_host(mgr, agent, new_id)
    }

    fn exportable_profile_files(&self, auth_kind: AccountAuthKind) -> &'static [&'static str] {
        accounts::exportable_profile_files(auth_kind)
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

    fn login_command(&self, _mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command(staging_dir)
    }

    fn has_isolated_login_credentials(&self, staging_dir: &Path) -> bool {
        accounts::has_isolated_login_credentials(staging_dir)
    }

    fn preserve_history_on_switch(
        &self,
        accounts: &AccountManager,
        cur: &SessionInfo,
        to_acc: &StoredAccount,
        external_id: &str,
    ) -> bool {
        copy_isolated_history_on_switch(&self.id, accounts, cur, to_acc, external_id)
    }
}

impl AgentSkills for QoderAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(cfg) = config_dir {
            dirs.push(cfg.join("skills"));
        }
        dirs.push(host_home.join(".qoder").join("skills"));
        dirs.push(host_home.join(".agents").join("skills"));
        dirs
    }

    fn skill_config_dir(&self, accounts: &AccountManager, eff_acc: Option<&str>) -> Option<PathBuf> {
        eff_acc.map(|id| accounts.profile_home(&self.id, id))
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

impl AgentTerminal for QoderAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![];
        if let Some(r) = &spec.resume {
            a.extend(["--resume".into(), r.clone()]);
        } else if let Some(id) = &spec.session_id {
            a.extend(["--session-id".into(), id.clone()]);
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.extend(["--model".into(), m.clone()]);
        }
        match spec.permission_mode.as_str() {
            "bypass" => a.push("--dangerously-skip-permissions".into()),
            "acceptEdits" => a.extend(["--permission-mode".into(), "accept_edits".into()]),
            _ => {}
        }
        a
    }

    fn pins_session_id(&self) -> bool {
        true
    }
}

impl AgentStatsSource for QoderAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        crate::stats::collect_jsonl_roots(&history::qoder_roots(), stats::parse_qoder, ctx)
    }
}

impl AiAgent for QoderAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "Qoder"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Qoder)
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS, PERMS),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: true,
            },
            effort: false,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: yi_proto::SessionUsageMode::Credits,
            history: HistoryCapability {
                supported: true,
                local_listable: false,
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
            update: update_cap("qodercli update", &["update"], None),
            resume_cli_template: Some("qodercli --resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer".into()),
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, _mode: SessionMode) -> &'static [&'static str] {
        PERMS
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        vec![home.join(".qoder").join("bin").join("qodercli")]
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
        tokio::spawn(crate::adapters::acp::run_with_dialect(
            spec,
            em,
            rx,
            Box::new(crate::adapters::acp::QoderDialect::new()),
        ));
    }

    fn on_subscribe_refresh(&self, hub: &Hub, rt: &Arc<SessionRt>, gen: u64) {
        let info = rt.info.lock().unwrap().clone();
        if info.mode != SessionMode::Structured || info.external_id.is_none() || hub.running_tx(rt).is_some() {
            return;
        }
        let account = hub.accounts.resolve(&self.id, info.account_id.as_deref());
        let cwd = Path::new(&info.cwd);
        let dir = match &account {
            Some(account) => qoder_tasks::config_dir(cwd, &account.env, &account.env_unset),
            None => qoder_tasks::config_dir(cwd, &Default::default(), &[]),
        };
        self.sync_native_plan_dir(hub, &info.id, gen, &dir);
    }

    fn sync_native_plan_dir(&self, hub: &Hub, id: &str, gen: u64, config_dir: &Path) -> bool {
        let Ok(info) = hub.info(id) else {
            return false;
        };
        let dir = info
            .external_id
            .as_deref()
            .filter(|_| info.mode == SessionMode::Structured)
            .and_then(|sid| qoder_tasks::task_dir(config_dir, sid));
        let Some(dir) = dir else {
            return false;
        };
        let entries = qoder_tasks::read(&dir);
        hub.sync_native_plan_snapshot(id, gen, dir, entries)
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
