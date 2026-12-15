//! OpenAI Codex (`codex`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod history;
pub mod adapter;
pub(crate) mod probe;
pub(crate) mod stats;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard,
    LoginCommandSpec, SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    copy_isolated_history_on_switch, detect_builtin_info, is_safe_session_id, perm_spec,
    resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentStatsSource,
    AgentSubagentLog, AgentTerminal, AiAgent, BoxFuture, LaunchContext, SlashDecision,
    StandardModelPolicy, TerminalMatchContext, TerminalTrackingStrategy,
};
use crate::hub::{error_detail_of, Emitter, Hub, RunRef};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "codex";
pub(crate) const BINARY_NAMES: &[&str] = &["codex"];
const PERMS_STRUCTURED: &[&str] = &["default", "acceptEdits", "auto", "plan", "bypass"];

static NO_DAEMON_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, bool>>,
> = std::sync::OnceLock::new();

/// Whether terminal-mode Codex needs `--no-daemon`. Newer Codex's interactive UI connects to a
/// shared background service by default, which keeps holding the session after exit so chat mode
/// later fails with "already has an active writer". Older versions don't recognize the flag, so
/// probe `--help` once per executable path.
fn codex_no_daemon(p: &Path) -> bool {
    let cache = NO_DAEMON_CACHE.get_or_init(Default::default);
    if let Some(v) = cache.lock().unwrap().get(p) {
        return *v;
    }
    let mut cmd = crate::adapters::std_command(p, &["--help".to_string()]);
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let Some(out) = crate::tools::run_with_timeout(&mut cmd, std::time::Duration::from_secs(8))
    else {
        return false;
    };
    let v = String::from_utf8_lossy(&out).contains("--no-daemon");
    cache.lock().unwrap().insert(p.to_path_buf(), v);
    v
}
const PERMS_TERMINAL: &[&str] = &["default", "auto", "plan", "bypass"];

pub struct CodexAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl CodexAgent {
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

fn auth_schema() -> AgentAuthSchema {
    AgentAuthSchema {
        oauth_label_key: "authChatgpt".into(),
        api_key_label_key: "authApiKey".into(),
        isolation_chip_key: None,
        login_flows: vec![
            AgentLoginFlowSpec {
                id: "device_auth".into(),
                mode: Some("device_auth".into()),
                dialog_kind: LoginDialogKind::Device,
                title_key: "optLoginCodexDevice".into(),
                subtitle_key: Some("optLoginCodexDeviceSub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
            AgentLoginFlowSpec {
                id: "interactive".into(),
                mode: Some("interactive".into()),
                dialog_kind: LoginDialogKind::Paste,
                title_key: "optLoginCodexBrowser".into(),
                subtitle_key: Some("optLoginCodexBrowserSub".into()),
                icon: "external".into(),
                local_only: true,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
        ],
        relogin_mode: Some("device_auth".into()),
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("OPENAI_API_KEY".into()),
                label: None,
                title_key: None,
                placeholder: Some("sk-…".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: None,
                label: None,
                title_key: None,
                placeholder: Some("https://api.openai.com/v1".into()),
                advanced: false,
            }),
            model: Some(ApiKeyFieldSpec {
                env: None,
                label: None,
                title_key: None,
                placeholder: None,
                advanced: true,
            }),
            auth_token: None,
            supports_provider: true,
            key_only: false,
            hint_key: None,
            name_title_key: None,
            add_title_key: Some("optApiKeyCodex".into()),
            add_subtitle_key: Some("optApiKeyCodexSub".into()),
        }),
        supports_convert: true,
        supports_endpoint_test: true,
    }
}

impl AgentHistory for CodexAgent {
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
            history::scan_codex_indexed,
        ))
    }
    fn session_exists(&self, external_id: &str, data_dir: Option<&Path>) -> bool {
        match data_dir {
            Some(dir) => history::find_codex_file_in(&dir.join("sessions"), external_id).is_some(),
            None => history::find_codex_file_in(&history::codex_root(), external_id).is_some(),
        }
    }
    fn read_offline(&self, external_id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        let p = self
            .session_file(external_id, data_dir)
            .ok_or_else(|| crate::history::session_not_found("Codex", external_id))?;
        history::read_codex_limited(&p, None).map(|(evs, _)| evs)
    }
    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let p = history::find_codex_file(external_id)
            .ok_or_else(|| crate::history::session_not_found("Codex", external_id))?;
        let size = std::fs::metadata(&p).ok().map(|m| m.len());
        let (evs, truncated) = history::read_codex_limited(&p, max_events)?;
        Ok((evs, truncated, size))
    }
    fn session_file(&self, external_id: &str, data_dir: Option<&Path>) -> Option<PathBuf> {
        if !is_safe_session_id(external_id) {
            return None;
        }
        if let Some(dir) = data_dir {
            if let Some(p) = history::find_codex_file_in(&dir.join("sessions"), external_id) {
                return Some(p);
            }
        }
        history::find_codex_file(external_id)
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
            crate::agents::common::jsonl_rewind::JsonlRewindFormat::RolloutEvents,
            hub,
            info,
            keep_user_turns,
        )
    }
}

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["codex auth", "codex", "openai-codex"],
    known_pairs: &[("Codex Auth", "default"), ("Codex Auth", "")],
    scoped_services: &[],
};

impl AgentAccountDriver for CodexAgent {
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

    fn parse_host_identity(&self, _mgr: &AccountManager, snap: &SnapshotBundle) -> AccountIdentity {
        accounts::parse_host_identity(snap)
    }

    fn parse_profile_dir_identity(&self, dir: &Path) -> AccountIdentity {
        accounts::parse_profile_dir_identity(dir)
    }

    fn enrich_view(
        &self,
        mgr: &AccountManager,
        acc: &StoredAccount,
        view: &mut AccountProfileView,
    ) {
        accounts::enrich_view(mgr, acc, view);
    }

    fn native_env_override_vars(&self) -> &'static [&'static str] {
        accounts::native_env_override_vars()
    }

    fn probe_native_status(
        &self,
        mgr: &AccountManager,
        _agent: &AgentId,
        stored: &[StoredAccount],
        _active_id: Option<&str>,
    ) -> ToolNativeStatus {
        accounts::probe_native_status(mgr, stored)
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
        is_import: bool,
    ) -> Result<()> {
        accounts::on_profile_saved(acc, profile_home, is_import)
    }

    fn exportable_profile_files(&self, auth_kind: AccountAuthKind) -> &'static [&'static str] {
        accounts::exportable_profile_files(auth_kind)
    }

    fn prefer_plan_in_api_key_label(&self) -> bool {
        true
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

    fn default_login_mode(&self) -> &'static str {
        "device_auth"
    }

    fn prepare_login_staging(&self, staging_dir: &Path) -> Result<()> {
        accounts::ensure_codex_profile_files(staging_dir, None)
    }

    fn login_command(&self, mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command(mode, staging_dir)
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

    fn supports_convert(&self) -> bool {
        true
    }

    fn convert_auth(
        &self,
        mgr: &AccountManager,
        account_id: &str,
        to: AccountAuthKind,
    ) -> Result<AccountProfileView> {
        accounts::convert_codex(mgr, account_id, to)
    }
}

impl AgentTerminal for CodexAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![];
        if let Some(r) = &spec.resume {
            a.extend(["resume".into(), r.clone()]);
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.extend(["--model".into(), m.clone()]);
        }
        match spec.permission_mode.as_str() {
            "bypass" => a.push("--dangerously-bypass-approvals-and-sandbox".into()),
            "auto" => a.push("--approve-for-me".into()),
            "plan" => a.extend([
                "--sandbox".into(),
                "read-only".into(),
                "--ask-for-approval".into(),
                "on-request".into(),
            ]),
            _ => {}
        }
        if let Some(e) = spec.effort.as_ref().filter(|e| !e.is_empty()) {
            a.extend(["-c".into(), format!("model_reasoning_effort={e}")]);
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::ProcessOwned
    }

    fn match_terminal_session<'a>(&'a self, ctx: TerminalMatchContext<'a>) -> BoxFuture<'a, Option<String>> {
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
            let cands = tokio::task::spawn_blocking(move || history::codex_term_candidates(since))
                .await
                .unwrap_or_default();
            let all: Vec<RunRef> = mine.into_iter().chain(ctx.other_runs.iter().cloned()).collect();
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

impl AgentProbe for CodexAgent {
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
        Some(Box::pin(probe::probe(settings, penv, false)))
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
        Some(Box::pin(probe::probe(settings, penv, true)))
    }

    fn on_quota_probe_error(&self, hub: &Arc<Hub>, account_id: &str, err: &anyhow::Error) {
        let is_codex_expired = error_detail_of(err)
            .as_ref()
            .is_some_and(|d| d.key == probe::CODEX_LOGIN_EXPIRED_KEY)
            || err.to_string() == probe::CODEX_LOGIN_EXPIRED;
        if is_codex_expired {
            hub.accounts.set_runtime_state_i18n(
                &self.id,
                account_id,
                AccountState::NeedsLogin,
                Some(probe::CODEX_LOGIN_EXPIRED.into()),
                Some(ErrorDetail::new(probe::CODEX_LOGIN_EXPIRED_KEY)),
            );
        }
    }

    fn has_cold_commands_probe(&self) -> bool {
        true
    }

    fn probe_cold_commands<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        cwd: &'a str,
        account_id: Option<&'a str>,
    ) -> Option<BoxFuture<'a, Result<Vec<SlashCommand>>>> {
        let hub = hub.clone();
        let cwd = PathBuf::from(cwd);
        let account_id = account_id.map(str::to_string);
        Some(Box::pin(async move {
            let skills = probe::codex_skills(&hub, &cwd, account_id.as_deref()).await?;
            Ok(crate::adapters::codex::merge_commands(&skills))
        }))
    }

    fn test_api_key(&self, cfg: &ApiKeyConfig) -> Option<Result<usize>> {
        Some(probe::test_api_key(cfg))
    }
}

impl AgentStatsSource for CodexAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        crate::stats::collect_jsonl_roots(&history::codex_roots(), stats::parse_codex, ctx)
    }
}

impl AgentSubagentLog for CodexAgent {
    fn prefer_memory_over_disk(&self) -> bool {
        true
    }

    fn memory_source_label(&self, task_id: &str) -> Option<String> {
        Some(format!("thread:{task_id}"))
    }

    fn read_disk_log(
        &self,
        _info: &SessionInfo,
        data_dir: Option<&Path>,
        task_id: &str,
        _output_file: Option<&str>,
        max_events: usize,
    ) -> Option<crate::history::SubagentDiskLog> {
        let path = history::find_codex_subagent_file(data_dir, task_id)?;
        history::read_codex_subagent_log(&path, max_events).ok()
    }
}

impl AiAgent for CodexAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "Codex"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Codex)
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS_STRUCTURED, PERMS_TERMINAL),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: true,
                allow_slash: true,
                allow_images: true,
            },
            effort: true,
            model_config: false,
            native_fork: true,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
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
                skill_at_zero: false,
                supports_builtin_review: true,
            },
            update: update_cap("codex update", &["update"], Some("@openai/codex")),
            resume_cli_template: Some("codex resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer2".into()),
            subagent_log_replay: true,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, mode: SessionMode) -> &'static [&'static str] {
        match mode {
            SessionMode::Structured => PERMS_STRUCTURED,
            SessionMode::Terminal => PERMS_TERMINAL,
        }
    }

    fn binary_names(&self) -> &'static [&'static str] {
        BINARY_NAMES
    }

    fn native_memory_sources(
        &self,
        _project_root: Option<&Path>,
        home: &Path,
    ) -> Vec<crate::agents::NativeMemorySource> {
        vec![crate::agents::NativeMemorySource {
            source: "codex-global",
            path: home.join(".codex").join("AGENTS.md"),
            scope: MemoryScope::Global,
            id_hint: Some("codex-global"),
            is_dir: false,
        }]
    }

    fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf> {
        resolve_builtin_program(self, settings)
    }

    fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
        detect_builtin_info(self, settings)
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], extra_args: &mut Vec<String>) -> Vec<Value> {
        for server in servers {
            extra_args.extend([
                "-c".into(),
                format!(
                    "mcp_servers.{}={}",
                    server.name,
                    crate::mcp::toml_value(&crate::mcp::cli_config_entry(server, true))
                ),
            ]);
        }
        vec![]
    }

    fn forget_probes(&self) {
        if let Some(c) = NO_DAEMON_CACHE.get() {
            c.lock().unwrap().clear();
        }
    }

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        if let Some(ext_id) = ctx.resume.as_deref() {
            if let Err(e) = accounts::sync_codex_rollout_provider(
                &ctx.hub.accounts,
                ctx.resolved_account.and_then(|r| r.data_dir.as_deref()),
                ext_id,
            ) {
                crate::warn!("failed to sync Codex session provider {ext_id}: {e:#}");
            }
        }
        if ctx.info.mode == SessionMode::Terminal && codex_no_daemon(ctx.program) {
            ctx.extra_args.push("--no-daemon".into());
        }
        Ok(())
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::codex::run(spec, em, rx));
    }

    fn classify_slash_input(&self, text: &str, _is_skill: bool) -> SlashDecision {
        let s = crate::adapters::codex::is_slash_command(text);
        SlashDecision {
            is_control_slash: s,
            defer_handoff: s,
            allow_handoff_on_compact: false,
        }
    }

    fn needs_resume_account_handoff(&self, has_account: bool) -> bool {
        has_account
    }

    fn needs_resume_fallback_digest(&self) -> bool {
        true
    }

    fn default_slash_commands(&self) -> Vec<SlashCommand> {
        crate::adapters::codex::slash_commands()
    }

    fn model_policy(&self) -> &dyn AgentModelPolicy {
        &self.model_policy
    }

    fn oneshot_prompt_args(&self) -> Option<Vec<String>> {
        Some(
            ["exec", "--skip-git-repo-check", "--sandbox", "read-only", "--ephemeral", "-"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        )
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
    fn stats(&self) -> Option<&dyn AgentStatsSource> {
        Some(self)
    }
    fn subagent_logs(&self) -> Option<&dyn AgentSubagentLog> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_inject_mcp_emits_toml_inline_table() {
        let agent = CodexAgent::new();
        let stdio: McpServerConfig = serde_json::from_value(serde_json::json!({
            "name": "probe",
            "command": "C:\\Program Files\\probe.exe",
            "args": ["a b"],
            "env": {"TOKEN": "secret"}
        }))
        .unwrap();
        let http: McpServerConfig = serde_json::from_value(serde_json::json!({
            "name": "remote",
            "transport": "http",
            "url": "https://example.com/mcp",
            "headers": {"Authorization": "Bearer x"}
        }))
        .unwrap();
        let mut args = vec!["--model".into(), "gpt-5".into()];
        let acp = agent.inject_mcp(&[stdio, http], &mut args);
        assert!(acp.is_empty());
        assert_eq!(args[0], "--model");
        assert_eq!(args[2], "-c");
        assert!(
            args[3].starts_with("mcp_servers.probe={")
                && args[3].contains("\"command\" = ")
                && args[3].contains("\"env\" = { \"TOKEN\" = \"secret\" }")
                && !args[3].contains("\":"),
            "expected TOML inline table, got: {}",
            args[3]
        );
        assert_eq!(args[4], "-c");
        assert!(
            args[5].starts_with("mcp_servers.remote={")
                && args[5].contains("\"http_headers\" = { \"Authorization\" = \"Bearer x\" }")
                && args[5].contains("\"url\" = \"https://example.com/mcp\""),
            "expected HTTP TOML inline table, got: {}",
            args[5]
        );
    }
}
