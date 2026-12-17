//! Goose (`goose`) AI Agent implementation.

pub(crate) mod dialect;
pub(crate) mod history;
pub(crate) mod probe;
pub(crate) mod provider_auth;
pub(crate) mod stats;

use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, inject_acp_mcp, perm_spec, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentHistory, AgentModelPolicy, AgentProbe, AgentProviderAuth, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, LaunchContext, NativeMemorySource, StandardModelPolicy,
    TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "goose";
pub(crate) const BINARY_NAMES: &[&str] = &["goose"];
const BRAND_COLOR: &str = "#ec4899";
const PERMS: &[&str] = &["default", "auto", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".goose/skills", ".agents/skills"];

pub struct GooseAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl GooseAgent {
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

impl AgentTerminal for GooseAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec!["session".into()];
        if let Some(r) = &spec.resume {
            a.extend(["-r".into(), "--session-id".into(), r.clone()]);
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::NewestInDir
    }
}

impl AgentHistory for GooseAgent {
    fn offline_readable(&self) -> bool {
        true
    }

    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async move {
            let db = history::goose_db_path();
            let since = ctx.opts.since_ms;
            let entries =
                tokio::task::spawn_blocking(move || history::list_goose_db(&db, since))
                    .await
                    .unwrap_or_default();
            crate::history::HistoryListContribution {
                entries: entries.into_iter().map(|e| (e, None)).collect(),
                ..Default::default()
            }
        })
    }

    fn session_exists(&self, external_id: &str, _data_dir: Option<&Path>) -> bool {
        history::session_exists(&history::goose_db_path(), external_id)
    }

    fn read_offline(&self, external_id: &str, _data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        history::read_goose_db_limited(&history::goose_db_path(), external_id, None)
            .map(|(evs, _)| evs)
    }

    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let db = history::goose_db_path();
        let (evs, trunc) = history::read_goose_db_limited(&db, external_id, max_events)?;
        Ok((evs, trunc, None))
    }

    fn session_file(&self, _external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        // Goose stores all sessions in a shared binary SQLite database (`sessions.db`); never expose
        // that shared binary path as a single-session transcript file (breaks handoff markdown export).
        None
    }

    fn has_user_messages(&self, external_id: &str, _file: Option<&Path>) -> bool {
        self.read_offline(external_id, None)
            .map(|evs| evs.iter().any(|e| matches!(e, EventBody::UserMessage { .. })))
            .unwrap_or(false)
    }
}

impl AgentProbe for GooseAgent {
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
        _penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        Some(Box::pin(async move {
            let q = probe::probe_quota().await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }
}

impl AgentProviderAuth for GooseAgent {
    fn summary_counts(&self) -> (usize, Option<String>) {
        provider_auth::summary_counts()
    }

    fn list(&self, logins: Vec<AccountLoginUpdate>) -> Result<ProviderAuthSummary> {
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
        answers: &BTreeMap<String, String>,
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

impl AgentSkills for GooseAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        vec![
            provider_auth::goose_config_dir().join("skills"),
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

impl AgentStatsSource for GooseAgent {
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
        let db = history::goose_db_path();
        stats::collect_usage(Some(&db), ctx)
    }
}

impl AiAgent for GooseAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }

    fn display_name(&self) -> &str {
        "Goose"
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
            effort: false,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::ProviderAuth,
            provider_multi_credential: true,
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
            update: update_cap("goose update", &["update"], None),
            resume_cli_template: Some("goose session -r --session-id {id}".into()),
            handoff_format_hint_key: None,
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
        _home: &Path,
    ) -> Vec<NativeMemorySource> {
        let mut out = Vec::new();
        if let Some(root) = project_root {
            out.push(NativeMemorySource {
                source: "goose-project",
                path: root.join(".goosehints"),
                scope: MemoryScope::Project,
                id_hint: Some("goose-project"),
                is_dir: false,
            });
        }
        out.push(NativeMemorySource {
            source: "goose-global",
            path: provider_auth::goose_config_dir().join(".goosehints"),
            scope: MemoryScope::Global,
            id_hint: Some("goose-global"),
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
        info.login_hint = Some("goose configure".to_string());
        info
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], _extra_args: &mut Vec<String>) -> Vec<Value> {
        inject_acp_mcp(servers)
    }

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        if provider_auth::should_disable_keyring(&ctx.env) {
            ctx.env.insert("GOOSE_DISABLE_KEYRING".into(), "true".into());
        }
        if ctx.info.mode == SessionMode::Terminal {
            let mode = match ctx.info.permission_mode.as_deref().unwrap_or("default") {
                "auto" => "smart_approve",
                "bypass" => "auto",
                _ => "approve",
            };
            ctx.env.insert("GOOSE_MODE".into(), mode.into());
            if let Some(m) = ctx.info.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let active_prov = ctx
                    .env
                    .get("GOOSE_PROVIDER")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(provider_auth::active_provider_name);
                let is_router = |p: &str| {
                    matches!(
                        p.to_ascii_lowercase().as_str(),
                        "openrouter"
                            | "litellm"
                            | "tetrate"
                            | "together"
                            | "aws_bedrock"
                            | "gcp_vertex_ai"
                    )
                };
                let mut split_applied = false;
                if let Some((prov, model)) = m.split_once('/') {
                    let is_known_prov = provider_auth::goose_catalog()
                        .iter()
                        .any(|c| c.id.eq_ignore_ascii_case(prov));
                    if is_known_prov && !model.is_empty() && !is_router(prov) {
                        match active_prov.as_deref() {
                            None => {
                                ctx.env.insert("GOOSE_PROVIDER".into(), prov.to_ascii_lowercase());
                                ctx.env.insert("GOOSE_MODEL".into(), model.to_string());
                                split_applied = true;
                            }
                            Some(ap) if ap.eq_ignore_ascii_case(prov) && !is_router(ap) => {
                                ctx.env.insert("GOOSE_MODEL".into(), model.to_string());
                                split_applied = true;
                            }
                            Some(_) => {}
                        }
                    }
                }
                if !split_applied {
                    ctx.env.insert("GOOSE_MODEL".into(), m.to_string());
                }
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
            Box::new(dialect::GooseDialect::new()),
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
