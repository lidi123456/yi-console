//! Amp CLI (`amp`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod adapter;
pub(crate) mod history;
pub(crate) mod probe;
pub(crate) mod stats;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard,
    LoginCommandSpec, SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{
    detect_builtin_info, perm_spec, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentTerminal, AiAgent, BoxFuture, LaunchContext, NativeMemorySource, StandardModelPolicy,
    TerminalTrackingStrategy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "amp";
pub(crate) const BINARY_NAMES: &[&str] = &["amp"];
const BRAND_COLOR: &str = "#f97316";
const PERMS: &[&str] = &["default", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".agents/skills", ".claude/skills"];

pub struct AmpAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
    /// Last resolved Amp binary path (including custom `DaemonSettings` overrides) for
    /// `AgentHistory::read_limited` / `read_offline` which do not receive `DaemonSettings`.
    last_program: RwLock<Option<PathBuf>>,
}

impl AmpAgent {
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

    fn cached_or_default_program(&self) -> Option<PathBuf> {
        if let Ok(g) = self.last_program.read() {
            if let Some(p) = g.as_ref().filter(|p| p.is_file()) {
                return Some(p.clone());
            }
        }
        crate::tools::resolve_agent_binary(ID, BINARY_NAMES, &DaemonSettings::default())
            .map(PathBuf::from)
    }
}

/// Convert a `McpServerConfig` into Amp's flat `--mcp-config` server entry schema.
/// Note: Amp's HTTP MCP entry expects `{url, headers?}` without Claude's `"type": "http"`.
fn amp_mcp_entry(server: &McpServerConfig) -> Value {
    match server.transport {
        McpTransport::Stdio => json!({
            "command": server.command,
            "args": server.args,
            "env": server.env,
        }),
        McpTransport::Http => {
            let mut obj = Map::new();
            obj.insert("url".into(), json!(server.url));
            if !server.headers.is_empty() {
                obj.insert("headers".into(), json!(server.headers));
            }
            Value::Object(obj)
        }
    }
}

fn parse_existing_mcp_map(raw: &str) -> Map<String, Value> {
    let text = if raw.trim_start().starts_with('{') {
        Some(raw.to_string())
    } else {
        std::fs::read_to_string(raw.trim()).ok()
    };
    let Some(v) = text.and_then(|s| serde_json::from_str::<Value>(&s).ok()) else {
        return Map::new();
    };
    if let Some(inner) = v.get("mcpServers").and_then(Value::as_object) {
        return inner.clone();
    }
    v.as_object().cloned().unwrap_or_default()
}

pub(crate) fn merge_amp_mcp_config(servers: &[McpServerConfig], extra_args: &mut Vec<String>) {
    if servers.is_empty() {
        return;
    }
    let mut existing_idx: Option<(usize, bool)> = None; // (index, is_equals_form)
    for (i, arg) in extra_args.iter().enumerate() {
        if arg == "--mcp-config" {
            existing_idx = Some((i, false));
        } else if arg.starts_with("--mcp-config=") {
            existing_idx = Some((i, true));
        }
    }

    let mut merged = match existing_idx {
        Some((idx, true)) => {
            parse_existing_mcp_map(extra_args[idx].trim_start_matches("--mcp-config="))
        }
        Some((idx, false)) => extra_args
            .get(idx + 1)
            .map(|v| parse_existing_mcp_map(v))
            .unwrap_or_default(),
        None => Map::new(),
    };

    for s in servers {
        merged.insert(s.name.clone(), amp_mcp_entry(s));
    }
    let serialized = Value::Object(merged).to_string();

    match existing_idx {
        Some((idx, true)) => {
            extra_args[idx] = format!("--mcp-config={serialized}");
        }
        Some((idx, false)) => {
            if idx + 1 < extra_args.len() {
                extra_args[idx + 1] = serialized;
            } else {
                extra_args.push(serialized);
            }
        }
        None => {
            extra_args.extend(["--mcp-config".into(), serialized]);
        }
    }
}

impl AgentTerminal for AmpAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = Vec::new();
        let resuming = spec
            .resume
            .as_deref()
            .map(str::trim)
            .filter(|s| history::is_valid_amp_thread_id(s));
        if let Some(r) = resuming {
            a.extend(["threads".into(), "continue".into(), r.to_string()]);
        }
        if let Some(m) = spec.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if adapter::is_amp_named_mode(m) {
                a.extend(["--mode".into(), m.to_string()]);
            } else {
                a.extend(["--model".into(), m.to_string()]);
                // `--effort` is only accepted by Amp when creating a new thread with an explicit model.
                if m.contains('/') && resuming.is_none() {
                    if let Some(e) = spec
                        .effort
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        a.extend(["--effort".into(), e.to_string()]);
                    }
                }
            }
        }
        if spec.permission_mode == "bypass" {
            a.push("--dangerously-allow-all".into());
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::None
    }
}

impl AgentHistory for AmpAgent {
    fn offline_readable(&self) -> bool {
        true
    }

    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async move {
            // Amp threads live remotely (`amp threads list --json`), never on local disk.
            if ctx.opts.local_only {
                return crate::history::HistoryListContribution::default();
            }
            let Ok(program) = self.resolve_program(ctx.settings) else {
                return crate::history::HistoryListContribution::default();
            };
            let (mut env, mut env_unset) = (BTreeMap::new(), Vec::new());
            if let Some(mgr) = ctx.accounts {
                if let Some(aid) = mgr.active_account_id(&self.id) {
                    if let Some(acc) = mgr.get_stored(&self.id, &aid) {
                        let launch = accounts::resolve_launch(mgr, &acc);
                        env = launch.env;
                        env_unset = launch.env_unset;
                    }
                }
            }
            let entries = history::list_threads(&program, &env, &env_unset, ctx.opts.since_ms).await;
            crate::history::HistoryListContribution {
                entries: entries.into_iter().map(|e| (e, None)).collect(),
                ..Default::default()
            }
        })
    }

    fn session_exists(&self, external_id: &str, _data_dir: Option<&Path>) -> bool {
        history::is_valid_amp_thread_id(external_id)
    }

    fn read_offline(&self, external_id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        let program = self
            .cached_or_default_program()
            .ok_or_else(|| crate::history::session_not_found("Amp", external_id))?;
        let (env, env_unset) = accounts::resolve_history_env(data_dir);
        let (evs, _) = history::export_thread_sync(&program, &env, &env_unset, external_id, None)?;
        Ok(evs)
    }

    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let program = self
            .cached_or_default_program()
            .ok_or_else(|| crate::history::session_not_found("Amp", external_id))?;
        let (env, env_unset) = accounts::resolve_history_env(None);
        let (evs, trunc) =
            history::export_thread_sync(&program, &env, &env_unset, external_id, max_events)?;
        Ok((evs, trunc, None))
    }

    fn session_file(&self, _external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        None
    }
}

impl AgentProbe for AmpAgent {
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
        settings: &'a DaemonSettings,
        penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        Some(Box::pin(async move {
            let q = probe::probe_quota(settings, penv).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }
}

impl AgentAccountDriver for AmpAgent {
    fn oauth_isolation(&self) -> AccountIsolation {
        AccountIsolation::HostActive
    }

    fn driver_capabilities(&self) -> AccountDriverCapabilities {
        accounts::driver_capabilities()
    }

    fn keyring_spec(&self) -> Option<&'static crate::keyring::KeyringSpec> {
        Some(&accounts::KEYRING_SPEC)
    }

    fn login_writes_global_keyring(&self) -> bool {
        true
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

    fn parse_host_identity(&self, _mgr: &AccountManager, snap: &SnapshotBundle) -> AccountIdentity {
        accounts::parse_host_identity(snap)
    }

    fn parse_profile_dir_identity(&self, dir: &Path) -> AccountIdentity {
        accounts::parse_profile_dir_identity(dir)
    }

    fn probe_native_status(
        &self,
        mgr: &AccountManager,
        agent: &AgentId,
        accounts: &[StoredAccount],
        active_id: Option<&str>,
    ) -> ToolNativeStatus {
        accounts::probe_native_status(mgr, agent, self, accounts, active_id)
    }

    fn native_env_override_vars(&self) -> &'static [&'static str] {
        &["AMP_API_KEY", "AMP_URL"]
    }

    fn on_profile_deleted(&self, profile_home: &Path) {
        accounts::on_profile_deleted(profile_home);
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

    fn exportable_profile_files(&self, auth_kind: AccountAuthKind) -> &'static [&'static str] {
        accounts::exportable_profile_files(auth_kind)
    }

    fn default_login_mode(&self) -> &'static str {
        "browser"
    }

    fn login_command(&self, _mode: &str, _staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command()
    }
}

impl AgentSkills for AmpAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(cfg) = config_dir {
            dirs.push(cfg.join("skills"));
        }
        dirs.push(accounts::amp_config_dir_for(host_home).join("skills"));
        dirs.push(host_home.join(".agents").join("skills"));
        dirs
    }

    fn skill_config_dir(&self, accounts_mgr: &AccountManager, eff_acc: Option<&str>) -> Option<PathBuf> {
        let aid = eff_acc?;
        let acc = accounts_mgr.get_stored(&self.id, aid)?;
        if acc.auth_kind == AccountAuthKind::ApiKey {
            Some(accounts_mgr.profile_home(&self.id, aid).join("config").join("amp"))
        } else {
            None
        }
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

impl AgentStatsSource for AmpAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        false
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        stats::collect_usage(ctx)
    }
}

impl AiAgent for AmpAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }

    fn display_name(&self) -> &str {
        "Amp"
    }

    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        None
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS, PERMS),
            bypass_restart: BypassRestartPolicy::OnToggle,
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
            update: update_cap("amp update", &["update", "--porcelain"], Some("@sourcegraph/amp")),
            resume_cli_template: Some("amp threads continue {id}".into()),
            handoff_format_hint_key: None,
            subagent_log_replay: false,
            native_statusline: false,
        }
    }

    fn permission_modes(&self, _mode: SessionMode) -> &'static [&'static str] {
        PERMS
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        vec![home.join(".amp").join("bin"), home.join(".local").join("bin")]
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
                source: "amp-project",
                path: root.join("AGENTS.md"),
                scope: MemoryScope::Project,
                id_hint: Some("amp-project"),
                is_dir: false,
            });
        }
        out.push(NativeMemorySource {
            source: "amp-global",
            path: accounts::amp_config_dir_for(home).join("AGENTS.md"),
            scope: MemoryScope::Global,
            id_hint: Some("amp-global"),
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
        info.login_hint = Some("amp login".to_string());
        info
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], extra_args: &mut Vec<String>) -> Vec<Value> {
        merge_amp_mcp_config(servers, extra_args);
        vec![]
    }

    fn prepare_launch(&self, _ctx: &mut LaunchContext<'_>) -> Result<()> {
        Ok(())
    }

    fn start_structured(
        &self,
        spec: StartSpec,
        em: Emitter,
        rx: mpsc::UnboundedReceiver<AdapterCmd>,
    ) {
        tokio::spawn(adapter::run(spec, em, rx));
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

    #[test]
    fn inject_mcp_uses_flat_schema_and_merges_existing_mcp_config_in_place() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Token".into(), "secret".into());
        let servers = vec![
            McpServerConfig {
                name: "yi_console".into(),
                transport: McpTransport::Stdio,
                command: "yi-agentd".into(),
                args: vec!["--mcp".into()],
                env: BTreeMap::new(),
                url: String::new(),
                headers: BTreeMap::new(),
                enabled: true,
                agents: vec![],
                tools: vec![],
            },
            McpServerConfig {
                name: "remote".into(),
                transport: McpTransport::Http,
                command: String::new(),
                args: vec![],
                env: BTreeMap::new(),
                url: "https://example.com/mcp".into(),
                headers,
                enabled: true,
                agents: vec![],
                tools: vec![],
            },
        ];

        let mut extra = vec![
            "--mcp-config".into(),
            r#"{"existing":{"command":"foo","args":[]}}"#.into(),
        ];
        merge_amp_mcp_config(&servers, &mut extra);
        // Must replace in place rather than inserting a duplicate argument.
        assert_eq!(extra.len(), 2);
        assert_eq!(extra[0], "--mcp-config");
        let parsed: Value = serde_json::from_str(&extra[1]).unwrap();
        assert!(parsed.get("mcpServers").is_none(), "must be flat map");
        assert_eq!(parsed["existing"]["command"], "foo");
        assert_eq!(parsed["yi_console"]["command"], "yi-agentd");
        assert_eq!(parsed["remote"]["url"], "https://example.com/mcp");
        assert!(parsed["remote"].get("type").is_none(), "HTTP entry must omit type");
        assert_eq!(parsed["remote"]["headers"]["X-Token"], "secret");
    }
}
