//! Claude Code (`claude`) AI Agent implementation.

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
    prepare_pinned_terminal_session, resolve_builtin_program, update_cap,
};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentStatsSource,
    AgentSubagentLog, AgentTerminal, AiAgent, BoxFuture, LaunchContext, NativeStatusLineSpec,
    StandardModelPolicy,
};
use crate::hub::{Emitter, Hub};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "claude";
pub(crate) const BINARY_NAMES: &[&str] = &["claude"];
const PERMS: &[&str] = &["default", "acceptEdits", "auto", "plan", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".claude/skills"];

pub struct ClaudeAgent {
    id: AgentId,
    model_policy: StandardModelPolicy,
}

impl ClaudeAgent {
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
        oauth_label_key: "authOauth".into(),
        api_key_label_key: "authApiKey".into(),
        isolation_chip_key: None,
        login_flows: vec![AgentLoginFlowSpec {
            id: "oauth".into(),
            mode: None,
            dialog_kind: LoginDialogKind::Paste,
            title_key: "optLoginClaude".into(),
            subtitle_key: Some("optLoginClaudeSub".into()),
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
                env: Some("ANTHROPIC_API_KEY".into()),
                label: None,
                title_key: None,
                placeholder: Some("sk-ant-…".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("ANTHROPIC_BASE_URL".into()),
                label: None,
                title_key: None,
                placeholder: Some("https://api.anthropic.com".into()),
                advanced: false,
            }),
            model: Some(ApiKeyFieldSpec {
                env: Some("ANTHROPIC_MODEL".into()),
                label: None,
                title_key: None,
                placeholder: None,
                advanced: false,
            }),
            auth_token: Some(ApiKeyFieldSpec {
                env: Some("ANTHROPIC_AUTH_TOKEN".into()),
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
            add_subtitle_key: Some("optApiKeyClaudeSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: true,
    }
}

impl AgentHistory for ClaudeAgent {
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
            history::scan_claude_indexed,
        ))
    }
    fn session_exists(&self, external_id: &str, data_dir: Option<&Path>) -> bool {
        match data_dir {
            Some(dir) => crate::history::find_projects_file_in(&dir.join("projects"), external_id).is_some(),
            None => history::claude_session_exists(external_id),
        }
    }
    fn read_offline(&self, external_id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
        let p = self
            .session_file(external_id, data_dir)
            .ok_or_else(|| crate::history::session_not_found("Claude", external_id))?;
        history::read_claude_limited(&p, None).map(|(evs, _)| evs)
    }
    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let p = history::find_claude_file(external_id)
            .ok_or_else(|| crate::history::session_not_found("Claude", external_id))?;
        let size = std::fs::metadata(&p).ok().map(|m| m.len());
        let (evs, truncated) = history::read_claude_limited(&p, max_events)?;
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
        history::find_claude_file(external_id)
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

impl AgentProbe for ClaudeAgent {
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

    fn test_api_key(&self, cfg: &ApiKeyConfig) -> Option<Result<usize>> {
        Some(probe::test_api_key(cfg))
    }
}

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["claude code", "claude-code", "claude"],
    known_pairs: &[("Claude Code-credentials", "")],
    scoped_services: &[],
};

impl AgentAccountDriver for ClaudeAgent {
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

    fn on_profile_deleted(&self, profile_home: &Path) {
        accounts::cleanup_profile_keychain(profile_home);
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

const MAX_CLAUDE_REPO_CMD_DEPTH: usize = 8;

fn collect_claude_repo_command_names(
    dir: &Path,
    prefix: &str,
    depth: usize,
    visited: &mut std::collections::HashSet<PathBuf>,
    out: &mut std::collections::HashSet<String>,
) {
    if depth > MAX_CLAUDE_REPO_CMD_DEPTH {
        return;
    }
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canon) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if let Some(sub) = path.file_name().and_then(|s| s.to_str()) {
                if !sub.starts_with('.') {
                    let next = if prefix.is_empty() {
                        sub.to_string()
                    } else {
                        format!("{prefix}:{sub}")
                    };
                    collect_claude_repo_command_names(&path, &next, depth + 1, visited, out);
                }
            }
        } else if meta.is_file()
            && path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                let name = if prefix.is_empty() {
                    stem.to_string()
                } else {
                    format!("{prefix}:{stem}")
                };
                out.insert(name.to_ascii_lowercase());
            }
        }
    }
}

impl AgentSkills for ClaudeAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(cfg) = config_dir {
            dirs.push(cfg.join("skills"));
        }
        dirs.push(host_home.join(".claude").join("skills"));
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
        // Tag repo-local `.claude/commands/*.md` custom commands across repo ancestors (excluding
        // `host_home`) as `scope: "repo"` so global cold-command caching never leaks project-specific
        // commands across repositories.
        let mut repo_cmd_names = std::collections::HashSet::new();
        let mut visited_dirs = std::collections::HashSet::new();
        for anc in crate::skills::repo_ancestors_excluding_home(cwd, host_home) {
            let repo_cmds_dir = anc.join(".claude").join("commands");
            if repo_cmds_dir.is_dir() {
                collect_claude_repo_command_names(
                    &repo_cmds_dir,
                    "",
                    0,
                    &mut visited_dirs,
                    &mut repo_cmd_names,
                );
            }
        }
        if !repo_cmd_names.is_empty() {
            for c in cmds.iter_mut() {
                if c.kind.is_none()
                    && c.scope.is_none()
                    && repo_cmd_names.contains(&c.name.to_ascii_lowercase())
                {
                    c.scope = Some("repo".into());
                }
            }
        }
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

impl AgentTerminal for ClaudeAgent {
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
        if let Some(e) = spec.effort.as_ref().filter(|e| !e.is_empty()) {
            a.extend(["--effort".into(), e.clone()]);
        }
        match spec.permission_mode.as_str() {
            "" | "default" => {}
            "bypass" => a.push("--dangerously-skip-permissions".into()),
            m => a.extend(["--permission-mode".into(), m.into()]),
        }
        a
    }

    fn pins_session_id(&self) -> bool {
        true
    }
}

impl AgentStatsSource for ClaudeAgent {
    fn uses_local_logs_for_tokens(&self) -> bool {
        true
    }

    fn collect_local_usage(
        &self,
        ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        crate::stats::collect_jsonl_roots(&history::claude_roots(), stats::parse_claude, ctx)
    }
}

impl AgentSubagentLog for ClaudeAgent {
    fn read_disk_log(
        &self,
        info: &SessionInfo,
        data_dir: Option<&Path>,
        task_id: &str,
        output_file: Option<&str>,
        max_events: usize,
    ) -> Option<crate::history::SubagentDiskLog> {
        let path = history::find_claude_subagent_file(
            data_dir,
            info.external_id.as_deref(),
            task_id,
            output_file,
        )?;
        history::read_claude_subagent_log(&path, max_events).ok()
    }
}

impl AiAgent for ClaudeAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "Claude Code"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Claude)
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS, PERMS),
            bypass_restart: BypassRestartPolicy::OnEnter,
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
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("claude update", &["update"], Some("@anthropic-ai/claude-code")),
            resume_cli_template: Some("claude --resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer".into()),
            subagent_log_replay: true,
            native_statusline: true,
        }
    }

    fn permission_modes(&self, _mode: SessionMode) -> &'static [&'static str] {
        PERMS
    }

    fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        if cfg!(windows) {
            vec![]
        } else {
            vec![home.join(".claude/local")]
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
                source: "claude-project",
                path: root.join("CLAUDE.local.md"),
                scope: MemoryScope::Project,
                id_hint: Some("claude-local"),
                is_dir: false,
            });
            let encoded: String = crate::memory::store::display_path(root)
                .chars()
                .map(|c| if c == '/' || c == '\\' || c == ':' { '-' } else { c })
                .collect();
            out.push(crate::agents::NativeMemorySource {
                source: "claude-auto-memory",
                path: home.join(".claude").join("projects").join(encoded).join("memory"),
                scope: MemoryScope::Project,
                id_hint: None,
                is_dir: true,
            });
        }
        out.push(crate::agents::NativeMemorySource {
            source: "claude-global",
            path: home.join(".claude").join("CLAUDE.md"),
            scope: MemoryScope::Global,
            id_hint: Some("claude-global"),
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

    fn inject_mcp(&self, servers: &[McpServerConfig], extra_args: &mut Vec<String>) -> Vec<Value> {
        if servers.is_empty() {
            return vec![];
        }
        let entries: std::collections::BTreeMap<&str, Value> = servers
            .iter()
            .map(|s| (s.name.as_str(), crate::mcp::cli_config_entry(s, false)))
            .collect();
        let config = json!({"mcpServers": entries}).to_string();
        if let Some(index) = extra_args.iter().rposition(|arg| arg == "--mcp-config") {
            extra_args.insert(index + 1, config);
        } else {
            extra_args.extend(["--mcp-config".into(), config]);
        }
        vec![]
    }

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        prepare_pinned_terminal_session(ctx, self);
        Ok(())
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::claude::run(spec, em, rx));
    }

    fn needs_resume_fallback_digest(&self) -> bool {
        true
    }

    fn model_policy(&self) -> &dyn AgentModelPolicy {
        &self.model_policy
    }

    fn native_statusline(&self, info: &SessionInfo, st: &StatusLineSettings) -> Option<NativeStatusLineSpec> {
        if !st.use_claude {
            return None;
        }
        crate::statusline::claude_command(&info.cwd).map(|command| NativeStatusLineSpec {
            command,
            source: "claude",
            use_bash: true,
        })
    }

    fn statusline_transcript_path(&self, info: &SessionInfo) -> Option<PathBuf> {
        let id = info.external_id.as_deref()?;
        history::find_claude_file(id)
    }

    fn oneshot_prompt_args(&self) -> Option<Vec<String>> {
        Some(
            ["-p", "--output-format", "text", "--no-session-persistence", "--tools", ""]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_inject_mcp_merges_after_existing_mcp_config_flag() {
        let agent = ClaudeAgent::new();
        let srv: McpServerConfig = serde_json::from_value(serde_json::json!({
            "name": "probe",
            "command": "probe-bin",
            "args": ["--stdio"],
            "env": {"K": "V"}
        }))
        .unwrap();
        let mut args = vec!["--mcp-config".into(), "user.json".into(), "--verbose".into()];
        let acp = agent.inject_mcp(&[srv.clone()], &mut args);
        assert!(acp.is_empty());
        assert_eq!(args.len(), 4);
        assert_eq!(args[0], "--mcp-config");
        assert!(args[1].contains("\"mcpServers\"") && args[1].contains("\"probe\""));
        assert_eq!(args[2], "user.json");
        assert_eq!(args[3], "--verbose");

        let mut fresh = vec!["--verbose".into()];
        agent.inject_mcp(&[srv], &mut fresh);
        assert_eq!(fresh.len(), 3);
        assert_eq!(fresh[1], "--mcp-config");
        assert!(fresh[2].contains("\"probe\""));
    }

    #[test]
    fn claude_classify_commands_walks_repo_ancestors_excludes_home_and_handles_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = home.join("work").join("my-repo");
        let sub = repo.join("packages").join("web");
        std::fs::create_dir_all(home.join(".claude").join("commands")).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".claude").join("commands").join("ops")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(home.join(".claude/commands/global-cmd.md"), "# global").unwrap();
        std::fs::write(repo.join(".claude/commands/deploy.md"), "# deploy").unwrap();
        std::fs::write(repo.join(".claude/commands/ops/release.md"), "# release").unwrap();

        #[cfg(unix)]
        {
            let ext_md = tmp.path().join("linked.md");
            std::fs::write(&ext_md, "# linked").unwrap();
            std::os::unix::fs::symlink(
                &ext_md,
                repo.join(".claude/commands/linked-cmd.md"),
            )
            .unwrap();
            // Symlink loop back to commands root must not cause infinite recursion.
            std::os::unix::fs::symlink(
                repo.join(".claude/commands"),
                repo.join(".claude/commands/loop"),
            )
            .unwrap();
        }

        let agent = ClaudeAgent::new();
        let mk = |name: &str| SlashCommand {
            name: name.into(),
            description: String::new(),
            hint: String::new(),
            kind: None,
            display_name: None,
            scope: None,
        };

        // From a nested repo subdirectory, ancestor `.claude/commands` entries are tagged `repo`.
        let mut cmds = vec![
            mk("compact"),
            mk("deploy"),
            mk("ops:release"),
            mk("linked-cmd"),
            mk("global-cmd"),
        ];
        agent.classify_commands(&mut cmds, &sub, None, &home);
        assert_eq!(cmds[0].scope, None);
        assert_eq!(cmds[1].scope.as_deref(), Some("repo"));
        assert_eq!(cmds[2].scope.as_deref(), Some("repo"));
        #[cfg(unix)]
        assert_eq!(cmds[3].scope.as_deref(), Some("repo"));
        assert_eq!(cmds[4].scope, None);

        // When cwd == host_home, ~/.claude/commands must NOT be misclassified as `repo`.
        let mut home_cmds = vec![mk("global-cmd"), mk("compact")];
        agent.classify_commands(&mut home_cmds, &home, None, &home);
        assert_eq!(home_cmds[0].scope, None);
        assert_eq!(home_cmds[1].scope, None);
    }
}
