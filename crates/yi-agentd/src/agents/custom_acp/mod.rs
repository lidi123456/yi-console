//! User-configured Custom ACP Agent (`"acp:<slug>"`) first-class `AiAgent` implementation.

pub(crate) mod probe;

use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{inject_acp_mcp, perm_spec};
use crate::agents::{
    AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AiAgent, BoxFuture, LaunchContext,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

const PERMS_STRUCTURED: &[&str] = &["default", "acceptEdits", "plan", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".agents/skills"];

pub struct CustomAcpAgent {
    id: AgentId,
    config: AcpAgentConfig,
    model_policy: CustomAcpModelPolicy,
}

impl CustomAcpAgent {
    pub fn try_new(config: AcpAgentConfig) -> Option<Self> {
        let id = match AgentId::custom_acp(&config.id) {
            Ok(id) => id,
            Err(e) => {
                crate::warn!("skipping custom ACP agent with invalid slug {:?}: {e}", config.id);
                return None;
            }
        };
        let slug = config.id.clone();
        Some(Self {
            id,
            config,
            model_policy: CustomAcpModelPolicy { slug },
        })
    }

    #[allow(dead_code)]
    pub fn config(&self) -> &AcpAgentConfig {
        &self.config
    }
}

impl AgentSkills for CustomAcpAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        vec![host_home.join(".agents").join("skills")]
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

struct CustomAcpModelPolicy {
    slug: String,
}

impl AgentModelPolicy for CustomAcpModelPolicy {
    fn cache_scope(&self, _hub: &Hub, _account_id: Option<&str>) -> Option<String> {
        Some(self.slug.clone())
    }

    fn uses_launched_account_as_scope(&self) -> bool {
        false
    }

    fn fallback_to_system_list(&self) -> bool {
        // Custom ACP agents never fall back to a bare "acp" catalog.
        false
    }

    fn supports_effort(&self) -> bool {
        true
    }
}

impl AgentHistory for CustomAcpAgent {
    fn offline_readable(&self) -> bool {
        false
    }
    fn supports_import(&self) -> bool {
        false
    }
    fn session_exists(&self, _external_id: &str, _data_dir: Option<&Path>) -> bool {
        false
    }
    fn read_offline(&self, _external_id: &str, _data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        Err(AppError::unsupported("history.toolUnsupported", "Custom ACP agents do not support offline history reading").into())
    }
    fn session_file(&self, _external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        None
    }
}

impl AgentProbe for CustomAcpAgent {
    fn probe_models<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        _settings: &'a DaemonSettings,
        _account_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::probe::ModelsProbe>> {
        let cfg = self.config.clone();
        let hub = hub.clone();
        let agent_id = self.id.clone();
        Box::pin(async move {
            if !cfg.enabled {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "acp.agentDisabled",
                    format!("Custom ACP agent is disabled: {}", cfg.name),
                )
                .param("name", cfg.name)
                .into());
            }
            let (models, commands) = probe::acp_agent_models_and_commands(&cfg).await?;
            if !commands.is_empty() {
                hub.save_probed_tool_commands(&agent_id, &commands, None);
            }
            Ok(crate::probe::ModelsProbe {
                models,
                authoritative_efforts: None,
            })
        })
    }
}

impl AiAgent for CustomAcpAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        &self.config.name
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Acp)
    }

    fn is_enabled(&self, settings: &DaemonSettings) -> bool {
        crate::acp_agents::find(settings, &self.config.id)
            .unwrap_or(&self.config)
            .enabled
    }

    fn capabilities(&self, settings: &DaemonSettings) -> AgentCapabilities {
        let cfg = crate::acp_agents::find(settings, &self.config.id).unwrap_or(&self.config);
        AgentCapabilities {
            structured: true,
            terminal: false,
            permission_modes: perm_spec(PERMS_STRUCTURED, &[]),
            bypass_restart: if crate::acp_agents::has_bypass_overrides(cfg) {
                BypassRestartPolicy::OnToggle
            } else {
                BypassRestartPolicy::Never
            },
            mid_turn_steer: SteerCapability::default(),
            effort: true,
            model_config: false,
            native_fork: false,
            mcp: cfg.pass_mcp_servers,
            auth_mode: AgentAuthMode::None,
            provider_multi_credential: false,
            quota: false,
            session_usage_mode: yi_proto::SessionUsageMode::Tokens,
            history: HistoryCapability {
                supported: false,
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
            update: UpdateCapability::default(),
            resume_cli_template: None,
            handoff_format_hint_key: None,
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, mode: SessionMode) -> &'static [&'static str] {
        match mode {
            SessionMode::Structured => PERMS_STRUCTURED,
            SessionMode::Terminal => &[],
        }
    }

    fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf> {
        let cfg = crate::acp_agents::find(settings, &self.config.id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "acp.agentNotFound",
                format!("Custom ACP agent not found: {}", self.config.name),
            )
            .param("name", self.config.name.clone())
        })?;
        if !cfg.enabled {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "acp.agentDisabled",
                format!("Custom ACP agent is disabled: {}", cfg.name),
            )
            .param("name", cfg.name.clone())
            .into());
        }
        crate::acp_agents::resolve_program(cfg).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "acp.commandNotFound",
                format!("Executable not found on PATH for {}: {}", cfg.name, cfg.command),
            )
            .param("name", cfg.name.clone())
            .param("command", cfg.command.clone())
            .into()
        })
    }

    fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
        let info = crate::acp_agents::detect_one(&self.config);
        AgentInfo {
            id: self.id.clone(),
            display_name: info.name,
            custom: true,
            enabled: info.enabled,
            available: info.available,
            path: info.path,
            version: info.version,
            color: info.color,
            login_hint: info.login_hint,
            oauth_isolation: AccountIsolation::HostActive,
            account_count: 0,
            active_account_id: None,
            active_account_label: None,
            capabilities: self.capabilities(settings),
        }
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], _extra_args: &mut Vec<String>) -> Vec<Value> {
        inject_acp_mcp(servers)
    }

    fn validate_create(&self, mode: SessionMode, settings: &DaemonSettings) -> Result<()> {
        if mode == SessionMode::Terminal {
            return Err(AppError::unsupported(
                "acp.terminalUnsupported",
                "Custom ACP agents support chat mode only",
            )
            .into());
        }
        let cfg = crate::acp_agents::find(settings, &self.config.id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "acp.agentNotFound",
                format!("Custom ACP agent not found: {}", self.config.id),
            )
            .param("name", self.config.id.clone())
        })?;
        if !cfg.enabled {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "acp.agentDisabled",
                format!("Custom ACP agent is disabled: {}", cfg.name),
            )
            .param("name", cfg.name.clone())
            .into());
        }
        Ok(())
    }

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        let cfg = crate::acp_agents::find(ctx.settings, &self.config.id).unwrap_or(&self.config);
        *ctx.extra_args = cfg.args.clone();
        *ctx.env = cfg.env.clone();
        *ctx.auth_method = cfg
            .auth_method
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        *ctx.acp_agent_id = Some(cfg.id.clone());
        *ctx.acp_agent_name = Some(cfg.name.clone());
        *ctx.acp_login_hint = cfg.login_hint.clone();
        *ctx.acp_pass_mcp = cfg.pass_mcp_servers;
        *ctx.acp_bypass_args = cfg.bypass_args.clone();
        *ctx.acp_bypass_env = cfg.bypass_env.clone();
        Ok(())
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::acp::run_with_dialect(
            spec,
            em,
            rx,
            Box::new(crate::adapters::acp::GenericAcpDialect::new()),
        ));
    }

    fn pre_send_check(&self, hub: &Hub, _info: &SessionInfo) -> Result<()> {
        let settings = hub.settings.read().unwrap();
        let cfg = crate::acp_agents::find(&settings, &self.config.id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "acp.agentNotFound",
                format!("Custom ACP agent not found: {}", self.config.name),
            )
            .param("name", self.config.name.clone())
        })?;
        if !cfg.enabled {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "acp.agentDisabled",
                format!("Custom ACP agent is disabled: {}", cfg.name),
            )
            .param("name", cfg.name.clone())
            .into());
        }
        Ok(())
    }

    fn needs_resume_account_handoff(&self, _has_account: bool) -> bool {
        true
    }

    fn extra_launch_fingerprint(&self, settings: &DaemonSettings, perm_mode: &str) -> Option<String> {
        crate::acp_agents::find(settings, &self.config.id)
            .map(|cfg| crate::acp_agents::fingerprint(cfg, perm_mode))
    }

    fn settings_changed(
        &self,
        old: &DaemonSettings,
        new: &DaemonSettings,
        _perm_mode: &str,
    ) -> bool {
        crate::acp_agents::find(old, &self.config.id) != crate::acp_agents::find(new, &self.config.id)
    }

    fn usage_bucket_key(&self) -> String {
        crate::acp_agents::usage_tool_key(Some(&self.config.id))
    }

    fn model_policy(&self) -> &dyn AgentModelPolicy {
        &self.model_policy
    }

    fn history(&self) -> Option<&dyn AgentHistory> {
        Some(self)
    }
    fn probe(&self) -> Option<&dyn AgentProbe> {
        Some(self)
    }
    fn skills(&self) -> Option<&dyn AgentSkills> {
        Some(self)
    }
}
