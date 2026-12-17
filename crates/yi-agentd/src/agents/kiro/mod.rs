//! Kiro CLI (`kiro-cli`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod history;
pub(crate) mod probe;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, DbRow, LoginCommandSpec,
    SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, perm_spec, resolve_builtin_program,
    update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentTerminal,
    AiAgent, BoxFuture, StandardModelPolicy, TerminalMatchContext, TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub, RunRef};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "kiro";
pub(crate) const BINARY_NAMES: &[&str] = &["kiro-cli"];
const PERMS_STRUCTURED: &[&str] = &["default", "acceptEdits", "plan", "bypass"];
const PERMS_TERMINAL: &[&str] = &["default", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".kiro/skills"];

pub struct KiroAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl KiroAgent {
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
        login_flows: vec![
            AgentLoginFlowSpec {
                id: "device".into(),
                mode: None,
                dialog_kind: LoginDialogKind::Device,
                title_key: "optLoginKiro".into(),
                subtitle_key: Some("optLoginKiroSub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
            AgentLoginFlowSpec {
                id: "terminal".into(),
                mode: None,
                dialog_kind: LoginDialogKind::Terminal,
                title_key: "optKiroTerminal".into(),
                subtitle_key: Some("optKiroTerminalSub".into()),
                icon: "terminal".into(),
                local_only: false,
                terminal_command: Some("kiro-cli login".into()),
                terminal_title_key: Some("terminalTitleKiro".into()),
                terminal_step_key: Some("terminalStep2Kiro".into()),
                terminal_note_key: Some("kiroTerminalNote".into()),
            },
        ],
        relogin_mode: None,
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("KIRO_API_KEY".into()),
                label: Some("KIRO_API_KEY".into()),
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
            add_title_key: None,
            add_subtitle_key: None,
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

impl AgentHistory for KiroAgent {
    fn offline_readable(&self) -> bool {
        false
    }
    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async move {
            let has_local_dir = history::kiro_cli_dir().is_dir();
            if has_local_dir {
                let mut contrib = crate::history::list_indexed_files(
                    ID,
                    ctx,
                    history::scan_kiro_indexed,
                )
                .await;
                if !contrib.entries.is_empty() || ctx.opts.local_only || !ctx.opts.refresh {
                    return contrib;
                }
                if let Ok(p) = self.resolve_program(ctx.settings) {
                    contrib.entries = history::list_kiro(&p)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|e| (e, None))
                        .collect();
                }
                contrib
            } else if !ctx.opts.local_only {
                let mut contrib = crate::history::HistoryListContribution::default();
                if let Ok(p) = self.resolve_program(ctx.settings) {
                    contrib.entries = history::list_kiro(&p)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|e| (e, None))
                        .collect();
                }
                contrib
            } else {
                crate::history::HistoryListContribution::default()
            }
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
    fn session_file(&self, external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        history::find_kiro_file(external_id)
    }
    fn has_user_messages(&self, _external_id: &str, file: Option<&Path>) -> bool {
        file.is_some_and(|p| crate::history::file_contains_needle(p, "\"kind\":\"Prompt\""))
    }
}

impl AgentProbe for KiroAgent {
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
        Some(Box::pin(probe::probe_acp(settings, penv, false)))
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
            let mut p = probe::probe_acp(settings, penv, true).await?;
            if let Some(q) = p.quota.as_mut().filter(|q| q["account"]["email"].is_null()) {
                if let Some(email) = probe::kiro_whoami_email(settings, penv).await {
                    q["account"]["email"] = json!(email);
                }
            }
            Ok(p)
        }))
    }
}

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["kiro", "q-cli", "amazon-q"],
    known_pairs: &[("kiro-cli", "default"), ("kiro", "default")],
    scoped_services: &[],
};

impl AgentAccountDriver for KiroAgent {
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

    fn take_db_rows(&self, home_dir: &Path) -> Result<Vec<DbRow>> {
        accounts::take_db_rows(home_dir)
    }

    fn restore_db_rows(&self, home_dir: &Path, rows: &[DbRow]) -> Result<()> {
        accounts::restore_db_rows(home_dir, rows)
    }

    fn on_snapshot_captured(
        &self,
        mgr: &AccountManager,
        snap: &SnapshotBundle,
        home: Option<&Path>,
    ) {
        accounts::learn_kiro_email(mgr, snap, home);
    }

    fn parse_host_identity(&self, _mgr: &AccountManager, snap: &SnapshotBundle) -> AccountIdentity {
        accounts::parse_host_identity(snap)
    }

    fn default_login_mode(&self) -> &'static str {
        "device_auth"
    }

    fn login_command(&self, _mode: &str, _staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command()
    }
}

impl AgentSkills for KiroAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        vec![host_home.join(".kiro").join("skills")]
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

impl AgentTerminal for KiroAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec!["chat".into()];
        if let Some(r) = &spec.resume {
            a.extend(["--resume-id".into(), r.clone()]);
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.extend(["--model".into(), m.clone()]);
        }
        if spec.permission_mode == "bypass" {
            a.push("--trust-all-tools".into());
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::ProcessOwned
    }

    fn sample_process_tree(&self) -> bool {
        true
    }

    fn match_terminal_session<'a>(&'a self, ctx: TerminalMatchContext<'a>) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let pids: HashSet<u32> = ctx.own_runs.iter().flat_map(|r| r.pids.iter().copied()).collect();
            if pids.is_empty() {
                return None;
            }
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
            let cands = tokio::task::spawn_blocking(move || history::kiro_term_candidates(&pids))
                .await
                .unwrap_or_default();
            crate::hub::terminal::match_runs_by_pid_lock(&mine, &cands)
                .into_iter()
                .filter(|c| !ctx.taken.contains(&c.id))
                .max_by_key(|c| c.updated)
                .map(|c| c.id)
        })
    }
}

impl AiAgent for KiroAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "Kiro"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Kiro)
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
                allow_images: false,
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
                local_listable: true,
                local_readable: false,
            },
            compact: CompactCapability {
                hide_user_bubble: false,
                allow_idle_active: true,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("kiro-cli update", &["update", "--non-interactive"], None),
            resume_cli_template: Some("kiro-cli chat --resume-id {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer3".into()),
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
            let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
            if local.is_empty() { vec![] } else { vec![PathBuf::from(local).join("Kiro-Cli")] }
        } else if cfg!(target_os = "macos") {
            vec![
                PathBuf::from("/Applications/Kiro.app/Contents/Resources/app/bin"),
                home.join("Applications/Kiro.app/Contents/Resources/app/bin"),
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
                source: "kiro-project",
                path: root.join(".kiro").join("steering"),
                scope: MemoryScope::Project,
                id_hint: None,
                is_dir: true,
            });
        }
        out.push(crate::agents::NativeMemorySource {
            source: "kiro-global",
            path: home.join(".kiro").join("steering"),
            scope: MemoryScope::Global,
            id_hint: None,
            is_dir: true,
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

    fn mcp_image_fallback_hint(&self, path: &Path, for_computer_use: bool) -> Option<String> {
        // Kiro CLI v2 serializes MCP image blocks as raw base64 text; its native file reader handles vision.
        Some(if for_computer_use {
            format!(
                "Yi Console captured the screenshot. Screenshot artifact: {}. Kiro CLI cannot view MCP image blocks directly: use your built-in read/fs_read image mode to open this exact image file before judging pixels. Read only this returned screenshot artifact, not other files. Do not infer screenshot contents from the accessibility tree.",
                path.display()
            )
        } else {
            format!(
                "Screenshot saved to {}. Kiro CLI cannot view MCP image blocks: open this exact file with your built-in image reading tool before judging pixels.",
                path.display()
            )
        })
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::acp::run_with_dialect(
            spec,
            em,
            rx,
            Box::new(crate::adapters::acp::KiroDialect::new()),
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
