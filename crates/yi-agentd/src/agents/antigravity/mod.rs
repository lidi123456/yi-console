//! Google Antigravity CLI (`agy`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod history;
pub(crate) mod probe;
pub(crate) mod stats;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, LoginCommandSpec, SnapshotBundle,
    StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, perm_spec, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentSubagentLog, AgentTerminal, AiAgent, BoxFuture, StandardModelPolicy,
    TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "antigravity";
pub(crate) const BINARY_NAMES: &[&str] = &["agy"];
const PERMS: &[&str] = &["default", "acceptEdits", "auto", "plan", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".agents/skills", ".agent/skills"];

pub struct AntigravityAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl AntigravityAgent {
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
        oauth_label_key: "authGoogle".into(),
        api_key_label_key: "authApiKey".into(),
        isolation_chip_key: None,
        login_flows: vec![AgentLoginFlowSpec {
            id: "oauth".into(),
            mode: None,
            dialog_kind: LoginDialogKind::Paste,
            title_key: "optLoginAgy".into(),
            subtitle_key: Some("optLoginAgySub".into()),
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
                env: Some("GEMINI_API_KEY".into()),
                label: Some("Gemini API Key".into()),
                title_key: None,
                placeholder: Some("AIza…".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("GOOGLE_GEMINI_BASE_URL".into()),
                label: None,
                title_key: None,
                placeholder: Some("https://generativelanguage.googleapis.com".into()),
                advanced: true,
            }),
            model: Some(ApiKeyFieldSpec {
                env: Some("GEMINI_MODEL".into()),
                label: None,
                title_key: None,
                placeholder: None,
                advanced: true,
            }),
            auth_token: None,
            supports_provider: false,
            key_only: false,
            hint_key: None,
            name_title_key: None,
            add_title_key: Some("optApiKeyAgy".into()),
            add_subtitle_key: Some("optApiKeyAgySub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: true,
    }
}

impl AgentHistory for AntigravityAgent {
    fn offline_readable(&self) -> bool {
        false
    }
    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async move {
            let mut contrib = crate::history::HistoryListContribution::default();
            let Ok(p) = self.resolve_program(ctx.settings) else {
                return contrib;
            };
            let agy_id = AgentId::builtin(ID);
            let resolved = ctx.accounts.and_then(|a| a.resolve(&agy_id, None));
            let account_key = resolved
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_else(|| "default".to_string());
            let cached_acp = ctx.store.and_then(|s| {
                s.load_history_acp_cache(ID, &account_key)
                    .ok()
                    .flatten()
            });
            let now = crate::util::now_ms();
            let cache_fresh = cached_acp
                .as_ref()
                .is_some_and(|(ts, _)| now.saturating_sub(*ts) < crate::history::ACP_CACHE_TTL_MS);

            if ctx.opts.local_only {
                if let Some((_, entries)) = cached_acp {
                    contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
                    contrib.from_cache = true;
                }
            } else if ctx.opts.cached_first && !ctx.opts.refresh {
                if let Some((_, entries)) = cached_acp {
                    contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
                    contrib.from_cache = true;
                    if !cache_fresh {
                        contrib.syncing = true;
                    }
                } else {
                    contrib.syncing = true;
                }
            } else {
                let env = resolved.as_ref().map(|r| r.env.clone()).unwrap_or_default();
                let unset = resolved.as_ref().map(|r| r.env_unset.clone()).unwrap_or_default();
                let auth_method = resolved.and_then(|r| r.auth_method);
                let probe_args = crate::adapters::acp::AcpDialect::probe_args(
                    &crate::adapters::acp::AntigravityDialect::new(),
                );
                if let Ok(entries) = crate::history::list_acp_singleflight(
                    &self.id,
                    &account_key,
                    &p,
                    &probe_args,
                    &env,
                    &unset,
                    auth_method.as_deref(),
                    ctx.store,
                )
                .await
                {
                    contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
                } else if let Some((_, entries)) = cached_acp {
                    contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
                    contrib.from_cache = true;
                }
            }
            contrib
        })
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

impl AgentProbe for AntigravityAgent {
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
            let q = probe::antigravity_account(settings, penv).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }

    fn test_api_key(&self, cfg: &ApiKeyConfig) -> Option<Result<usize>> {
        Some(probe::test_api_key(cfg))
    }
}

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["antigravity", "gemini-cli", "google.antigravity", "jetski"],
    known_pairs: &[
        ("antigravity-oauth-token", "oauth-token"),
        ("antigravity-oauth-token", "default"),
        ("antigravity-cli", "oauth-token"),
        ("antigravity-cli", "default"),
        ("antigravity", "oauth-token"),
        ("antigravity", "default"),
        ("gemini-cli-oauth", "main-account"),
    ],
    scoped_services: &["gemini"],
};

impl AgentAccountDriver for AntigravityAgent {
    fn oauth_isolation(&self) -> AccountIsolation {
        AccountIsolation::HostActive
    }

    fn driver_capabilities(&self) -> AccountDriverCapabilities {
        accounts::driver_capabilities()
    }

    fn keyring_spec(&self) -> Option<&'static crate::keyring::KeyringSpec> {
        Some(&KEYRING_SPEC)
    }

    fn login_writes_global_keyring(&self) -> bool {
        true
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

    fn native_env_override_vars(&self) -> &'static [&'static str] {
        accounts::native_env_override_vars()
    }

    fn native_env_override_detail(&self) -> Option<(String, ErrorDetail)> {
        accounts::native_env_override_detail()
    }

    fn default_login_mode(&self) -> &'static str {
        "oauth"
    }

    fn login_command(&self, _mode: &str, _staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command()
    }
}

impl AgentSkills for AntigravityAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        vec![host_home.join(".gemini").join("config").join("skills")]
    }

    fn classify_commands(
        &self,
        cmds: &mut [SlashCommand],
        cwd: &Path,
        config_dir: Option<&Path>,
        host_home: &Path,
    ) {
        let local = self.scan_local_skills(cwd, config_dir, host_home);
        crate::skills::classify_commands_with_skills(
            cmds,
            &local,
            Some(|cmd| {
                matches!(
                    cmd.name.as_str(),
                    "agy-customizations" | "antigravity-guide" | "run-workflow" | "swarm"
                )
                .then_some("system")
            }),
        );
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

impl AgentTerminal for AntigravityAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![];
        if let Some(r) = &spec.resume {
            a.extend(["--conversation".into(), r.clone()]);
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.extend(["--model".into(), m.clone()]);
        }
        if let Some(e) = spec.effort.as_ref().filter(|e| !e.is_empty()) {
            a.extend(["--effort".into(), e.clone()]);
        }
        match spec.permission_mode.as_str() {
            "bypass" => a.push("--dangerously-skip-permissions".into()),
            "acceptEdits" => a.extend(["--mode".into(), "accept-edits".into()]),
            m @ ("auto" | "plan") => a.extend(["--mode".into(), m.into()]),
            _ => {}
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::NewestInDir
    }
}

impl AgentStatsSource for AntigravityAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn uses_partial_transcript_coverage(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        stats::collect_usage(&history::antigravity_brain_root(), ctx)
    }
}

impl AgentSubagentLog for AntigravityAgent {
    fn read_disk_log(
        &self,
        _info: &SessionInfo,
        _data_dir: Option<&Path>,
        task_id: &str,
        _output_file: Option<&str>,
        max_events: usize,
    ) -> Option<crate::history::SubagentDiskLog> {
        crate::adapters::acp::read_agy_subagent_log(task_id, max_events)
    }
}

impl AiAgent for AntigravityAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "Antigravity"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Antigravity)
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS, PERMS),
            bypass_restart: BypassRestartPolicy::OnToggle,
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
            session_usage_mode: yi_proto::SessionUsageMode::Tokens,
            history: HistoryCapability {
                supported: true,
                local_listable: false,
                local_readable: false,
            },
            compact: CompactCapability {
                hide_user_bubble: true,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("agy update", &["update"], None),
            resume_cli_template: Some("agy --conversation {id}".into()),
            handoff_format_hint_key: None,
            subagent_log_replay: true,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, _mode: SessionMode) -> &'static [&'static str] {
        PERMS
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        if cfg!(windows) {
            let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
            if local.is_empty() {
                vec![]
            } else {
                vec![PathBuf::from(local).join("agy").join("bin")]
            }
        } else if cfg!(target_os = "macos") {
            vec![
                home.join(".antigravity/bin"),
                PathBuf::from("/Applications/Antigravity.app/Contents/Resources/app/bin"),
                home.join("Applications/Antigravity.app/Contents/Resources/app/bin"),
            ]
        } else {
            vec![]
        }
    }

    fn binary_names(&self) -> &'static [&'static str] {
        BINARY_NAMES
    }

    fn native_memory_sources(
        &self,
        project_root: Option<&Path>,
        home: &Path,
    ) -> Vec<crate::agents::NativeMemorySource> {
        let mut out = Vec::new();
        if let Some(root) = project_root {
            out.push(crate::agents::NativeMemorySource {
                source: "antigravity-project",
                path: root.join(".agents").join("rules"),
                scope: MemoryScope::Project,
                id_hint: None,
                is_dir: true,
            });
            out.push(crate::agents::NativeMemorySource {
                source: "antigravity-project",
                path: root.join("GEMINI.md"),
                scope: MemoryScope::Project,
                id_hint: Some("gemini-rules"),
                is_dir: false,
            });
        }
        out.push(crate::agents::NativeMemorySource {
            source: "antigravity-global",
            path: home.join(".gemini").join("GEMINI.md"),
            scope: MemoryScope::Global,
            id_hint: Some("gemini-global"),
            is_dir: false,
        });
        out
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
            Box::new(crate::adapters::acp::AntigravityDialect::new()),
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
    fn subagent_logs(&self) -> Option<&dyn AgentSubagentLog> {
        Some(self)
    }
}
