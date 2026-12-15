//! CodeBuddy Code (`codebuddy`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod history;
pub(crate) mod dialect;
pub(crate) mod probe;
pub(crate) mod stats;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, is_safe_session_id, perm_spec,
    prepare_pinned_terminal_session, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, LaunchContext, StandardModelPolicy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "codebuddy";
pub(crate) const BINARY_NAMES: &[&str] = &["codebuddy", "cbc"];
const PERMS: &[&str] = &["default", "acceptEdits", "plan", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".codebuddy/skills", ".agents/skills"];

pub struct CodebuddyAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl CodebuddyAgent {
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
        isolation_chip_key: Some("chipSharedIde".into()),
        login_flows: vec![AgentLoginFlowSpec {
            id: "terminal".into(),
            mode: None,
            dialog_kind: LoginDialogKind::Terminal,
            title_key: "optCodebuddyTerminal".into(),
            subtitle_key: Some("optCodebuddyTerminalSub".into()),
            icon: "terminal".into(),
            local_only: false,
            terminal_command: Some("codebuddy".into()),
            terminal_title_key: Some("terminalTitleCodebuddy".into()),
            terminal_step_key: Some("terminalStep2Codebuddy".into()),
            terminal_note_key: Some("codebuddyIdeNote".into()),
        }],
        relogin_mode: None,
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("CODEBUDDY_API_KEY".into()),
                label: None,
                title_key: None,
                placeholder: None,
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("CODEBUDDY_BASE_URL".into()),
                label: None,
                title_key: None,
                placeholder: Some("https://…".into()),
                advanced: false,
            }),
            model: Some(ApiKeyFieldSpec {
                env: Some("CODEBUDDY_MODEL".into()),
                label: None,
                title_key: None,
                placeholder: None,
                advanced: true,
            }),
            auth_token: Some(ApiKeyFieldSpec {
                env: Some("CODEBUDDY_AUTH_TOKEN".into()),
                label: None,
                title_key: None,
                placeholder: None,
                advanced: true,
            }),
            supports_provider: false,
            key_only: false,
            hint_key: None,
            name_title_key: None,
            add_title_key: None,
            add_subtitle_key: None,
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

impl AgentHistory for CodebuddyAgent {
    fn offline_readable(&self) -> bool {
        false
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
                history::scan_codebuddy_indexed,
            )
            .await
        })
    }
    fn session_exists(&self, external_id: &str, _data_dir: Option<&Path>) -> bool {
        if !is_safe_session_id(external_id) {
            return false;
        }
        let root = history::codebuddy_root();
        let file = format!("{external_id}.jsonl");
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .any(|d| d.path().join(&file).is_file())
    }
    fn read_offline(&self, _external_id: &str, _data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        Err(AppError::unsupported(
            "history.resumeRequiredToView",
            "Resume this session to view history for this tool",
        )
        .into())
    }
    fn session_file(&self, external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        if !is_safe_session_id(external_id) {
            return None;
        }
        history::find_codebuddy_file(external_id)
    }
    fn has_user_messages(&self, _external_id: &str, file: Option<&Path>) -> bool {
        file.is_some_and(|p| crate::history::file_contains_needle(p, "\"role\":\"user\""))
    }
    fn clone_truncate_native_history(
        &self,
        hub: &Hub,
        info: &SessionInfo,
        keep_user_turns: usize,
    ) -> Option<String> {
        crate::agents::common::jsonl_rewind::clone_truncated_native_history(
            self,
            crate::agents::common::jsonl_rewind::JsonlRewindFormat::FlatMessages,
            hub,
            info,
            keep_user_turns,
        )
    }
}

impl AgentProbe for CodebuddyAgent {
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
            let q = probe::codebuddy_account(settings).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }
}

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["codebuddy", "cbc"],
    known_pairs: &[("codebuddy", "default"), ("codebuddy-code", "default")],
    scoped_services: &[],
};

impl AgentAccountDriver for CodebuddyAgent {
    fn oauth_isolation(&self) -> AccountIsolation {
        AccountIsolation::HostActive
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

    fn resolve_launch(&self, _mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
        accounts::resolve_launch(acc)
    }

    fn host_auth_paths(&self, home_dir: &Path) -> Vec<(String, PathBuf)> {
        accounts::host_auth_paths(home_dir)
    }

    fn parse_host_identity(&self, _mgr: &AccountManager, snap: &SnapshotBundle) -> AccountIdentity {
        accounts::parse_host_identity(snap)
    }
}

impl AgentSkills for CodebuddyAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        vec![
            host_home.join(".codebuddy").join("skills"),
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

impl AgentTerminal for CodebuddyAgent {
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
            "bypass" => a.extend(["--permission-mode".into(), "bypassPermissions".into()]),
            m @ ("acceptEdits" | "plan") => a.extend(["--permission-mode".into(), m.into()]),
            _ => {}
        }
        a
    }

    fn pins_session_id(&self) -> bool {
        true
    }
}

impl AgentStatsSource for CodebuddyAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        crate::stats::collect_jsonl_roots(
            &[history::codebuddy_root()],
            stats::parse_codebuddy,
            ctx,
        )
    }
}

impl AiAgent for CodebuddyAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "CodeBuddy"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Codebuddy)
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
            session_usage_mode: yi_proto::SessionUsageMode::Tokens,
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
            update: update_cap("codebuddy update", &["update"], Some("@tencent-ai/codebuddy-code")),
            resume_cli_template: Some("codebuddy --resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer4".into()),
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, _mode: SessionMode) -> &'static [&'static str] {
        PERMS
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
                source: "codebuddy-project",
                path: root.join(".codebuddy").join("rules"),
                scope: MemoryScope::Project,
                id_hint: None,
                is_dir: true,
            });
        }
        out.push(crate::agents::NativeMemorySource {
            source: "codebuddy-global",
            path: home.join(".codebuddy").join("CODEBUDDY.md"),
            scope: MemoryScope::Global,
            id_hint: Some("codebuddy-global"),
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

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        prepare_pinned_terminal_session(ctx, self);
        Ok(())
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::acp::run_with_dialect(
            spec,
            em,
            rx,
            Box::new(dialect::CodebuddyDialect::new()),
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
