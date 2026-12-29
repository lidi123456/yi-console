//! Core AI Agent interface (`AiAgent`), 8 cohesive capability sub-traits, and `AgentRegistry`.
//!
//! Architecture invariants:
//! - `crates/yi-agentd/src/hub/` never branches on concrete agent IDs; it resolves `Arc<dyn AiAgent>`
//!   from `AgentRegistry` and calls interface methods exclusively.
//! - Built-in AI agents and user-configured custom ACP agents (`"acp:<slug>"`) share the exact same
//!   `AiAgent` trait and `AgentId` identity model.

pub mod amp;
pub mod antigravity;
pub mod claude;
pub mod codebuddy;
pub mod codex;
pub mod common;
pub mod cursor;
pub mod custom_acp;
pub mod devin;
pub mod github_copilot;
pub mod goose;
pub mod grok;
pub mod kimi;
pub mod kiro;
pub mod opencode;
pub mod pi;
pub mod qoder;
pub mod trae;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, DbRow,
    HostLockGuard, LoginCommandSpec, LoginTransport, ResolvedAccount, SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::hub::{Emitter, Hub, RunRef, SessionRt};
use anyhow::Result;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use yi_proto::*;

/// Heap-allocated boxed future used by async trait methods without requiring `async-trait`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Classification of leading slash input for a structured turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashDecision {
    /// Control slash command (`/clear`, `/compact`, `/review`, etc.) that skips git checkpoints & worktree rename.
    pub is_control_slash: bool,
    /// Defer pending handoff/context wrappers so the leading `/` stays at character 0.
    pub defer_handoff: bool,
    /// Allow pending handoff context to be folded even when `defer_handoff` is true (e.g. emulated `/compact`).
    pub allow_handoff_on_compact: bool,
}

/// One native rules / memory file or directory exposed by an agent for `memory.scan_import`.
#[derive(Debug, Clone)]
pub struct NativeMemorySource {
    pub source: &'static str,
    pub path: PathBuf,
    pub scope: MemoryScope,
    pub id_hint: Option<&'static str>,
    pub is_dir: bool,
}

/// Native status-line command configuration reused from an agent's own settings.
#[derive(Debug, Clone)]
pub struct NativeStatusLineSpec {
    pub command: String,
    pub source: &'static str,
    pub use_bash: bool,
}

/// Mutable launch context passed into `AiAgent::prepare_launch`.
pub struct LaunchContext<'a> {
    pub hub: &'a Hub,
    pub info: &'a SessionInfo,
    pub settings: &'a DaemonSettings,
    pub program: &'a Path,
    pub resolved_account: Option<&'a ResolvedAccount>,
    pub resume: &'a mut Option<String>,
    pub session_id: &'a mut Option<String>,
    pub extra_args: &'a mut Vec<String>,
    pub env: &'a mut std::collections::BTreeMap<String, String>,
    pub auth_method: &'a mut Option<String>,
    pub acp_agent_id: &'a mut Option<String>,
    pub acp_agent_name: &'a mut Option<String>,
    pub acp_login_hint: &'a mut Option<String>,
    pub acp_pass_mcp: &'a mut bool,
    pub acp_bypass_args: &'a mut Vec<String>,
    pub acp_bypass_env: &'a mut std::collections::BTreeMap<String, String>,
}

/// Strategy used to discover/track external session IDs for terminal-mode sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalTrackingStrategy {
    /// No terminal session discovery needed (session ID is pinned or terminal unsupported).
    None,
    /// Match the newest unclaimed session in the same directory when `external_id` is absent.
    NewestInDir,
    /// Active process-run ownership matching (periodically refreshed every minute while running).
    ProcessOwned,
}

/// Context passed to `AgentTerminal::match_terminal_session`.
pub struct TerminalMatchContext<'a> {
    pub info: &'a SessionInfo,
    pub own_runs: &'a [crate::hub::TermRun],
    pub other_runs: &'a [RunRef],
    pub taken: &'a HashSet<String>,
}

/// Policy interface for per-agent model catalogs, scopes, validation, effort sanitization,
/// and dynamic model parameters.
pub trait AgentModelPolicy: Send + Sync {
    /// Scope discriminator for saved model lists and command caches (`None` = system login).
    fn cache_scope(&self, hub: &Hub, account_id: Option<&str>) -> Option<String> {
        self.scope_agent_id()
            .and_then(|id| hub.accounts.resolve_id(id, account_id))
    }

    /// Agent ID used by default `cache_scope`; overridden to `None` when scope is not account-based.
    fn scope_agent_id(&self) -> Option<&AgentId> {
        None
    }

    /// Whether a running process's model/command report uses its launch-time account (`true`)
    /// or always uses `cache_scope` (`false`, e.g. custom ACP agents).
    fn uses_launched_account_as_scope(&self) -> bool {
        true
    }

    /// Whether missing per-scope saved models fall back to the bare `<agent>` list.
    fn fallback_to_system_list(&self) -> bool {
        true
    }

    /// Whether thinking effort levels are adjustable for this agent.
    fn supports_effort(&self) -> bool {
        false
    }

    /// Whether dynamic per-model config parameters (`session.setModelConfig`) are supported.
    fn supports_model_config(&self) -> bool {
        false
    }

    /// Normalize a model string into its canonical base model id (e.g. strip legacy `[k=v]` suffixes).
    fn normalize_model_id<'a>(&self, model: &'a str) -> &'a str {
        model
    }

    /// Return true when a freshly reported model list looks anomalously truncated relative to `saved`.
    fn is_truncated_list(&self, _models: &[ModelOption], _saved: &[ModelOption]) -> bool {
        false
    }

    /// Whether `refresh_models` should retry once within `MODELS_BUDGET` when the probe returns empty/truncated.
    fn retry_on_incomplete_probe(&self) -> bool {
        false
    }

    /// Whether `agents.models` should trigger a probe even when a cached list already exists.
    fn needs_models_probe(&self, _has_saved: bool) -> bool {
        !_has_saved
    }

    /// Record completion of a full/partial model probe (e.g. persisting OpenCode effort sweep progress).
    fn on_probe_result(&self, _hub: &Hub, _complete: bool) {}

    /// Hook invoked when `session.models` is opened on a session (triggers lazy background discovery if needed).
    fn on_session_models_open(
        &self,
        _hub: &Arc<Hub>,
        _rt: &Arc<SessionRt>,
        _info: &SessionInfo,
        _models: &[ModelOption],
    ) {
    }

    /// Optional single-flight probe hook for agents needing serialized background+foreground probing.
    fn probe_models_once<'a>(
        &'a self,
        _hub: &'a Arc<Hub>,
        _account: Option<String>,
        _had_cached: bool,
    ) -> Option<BoxFuture<'a, Vec<ModelOption>>> {
        None
    }

    /// Whether a cached empty `model_configs` entry has been re-confirmed since daemon startup.
    fn is_empty_config_confirmed(&self, _model: &str) -> bool {
        true
    }

    /// Mark a model's `model_configs` entry as confirmed since daemon startup.
    fn mark_config_confirmed(&self, _model: &str) {}

    /// Reset in-memory probe/confirmation state (for tests).
    #[cfg(test)]
    #[allow(dead_code)]
    fn reset_test_state(&self) {}
}

/// Default model policy for standard built-in agents.
pub struct StandardModelPolicy {
    pub agent: AgentId,
    pub effort: bool,
}

impl AgentModelPolicy for StandardModelPolicy {
    fn scope_agent_id(&self) -> Option<&AgentId> {
        Some(&self.agent)
    }

    fn supports_effort(&self) -> bool {
        self.effort
    }
}

// ---------- 8 Cohesive Domain Capability Sub-Traits ----------

/// Sub-trait 1: Interactive terminal mode CLI args and external session ID discovery.
pub trait AgentTerminal: Send + Sync {
    /// Build CLI arguments for interactive terminal mode (excluding `extra_args`).
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String>;

    /// Whether a fresh terminal session pins its session ID via CLI flag (`--session-id`).
    fn pins_session_id(&self) -> bool {
        false
    }

    /// External session tracking strategy in terminal mode.
    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::None
    }

    /// Whether the PTY adapter should periodically sample descendant PIDs for lockfile session matching.
    fn sample_process_tree(&self) -> bool {
        false
    }

    /// Match this terminal session's own process runs to candidate external session IDs.
    fn match_terminal_session<'a>(
        &'a self,
        _ctx: TerminalMatchContext<'a>,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/// Sub-trait 2: Session history listing, offline reading, native fork, mode-switch migration, and native rewind.
pub trait AgentHistory: Send + Sync {
    /// Whether this agent's session history can be read offline from local files on import/create.
    fn offline_readable(&self) -> bool {
        false
    }

    /// Whether switching chat <-> terminal mode imports history offline (defaults to `offline_readable`).
    fn offline_readable_on_mode_switch(&self) -> bool {
        self.offline_readable()
    }

    /// Whether an imported session with 0 stored user messages still needs adapter replay on launch.
    fn needs_replay_when_empty(&self) -> bool {
        !self.offline_readable()
    }

    /// Whether `history.import` accepts importing external sessions for this agent.
    fn supports_import(&self) -> bool {
        true
    }

    /// Whether `create(resumeId)` with an isolated account can copy an existing host session file.
    fn supports_account_history_copy(&self) -> bool {
        false
    }

    /// Collect external session history entries for `history.list` / terminal matching.
    fn list_history<'a>(
        &'a self,
        _ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async { crate::history::HistoryListContribution::default() })
    }

    /// Check whether a native session exists in `data_dir` (or default host home when `None`).
    fn session_exists(&self, external_id: &str, data_dir: Option<&Path>) -> bool;

    /// Read offline history events for `external_id`.
    fn read_offline(&self, external_id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>>;

    /// Read offline history events for `external_id` with an optional cap (used by `history.read`).
    fn read_limited(
        &self,
        external_id: &str,
        max_events: Option<usize>,
    ) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
        let _ = (external_id, max_events);
        Err(AppError::unsupported(
            "history.resumeRequiredToView",
            "Resume this session to view history for this tool",
        )
        .into())
    }

    /// Locate the primary session log file path for `external_id` (used by handoff / rewind).
    fn session_file(&self, external_id: &str, data_dir: Option<&Path>) -> Option<PathBuf>;

    /// Check whether a terminal-mode session's native store contains at least one user message.
    fn has_user_messages(&self, external_id: &str, file: Option<&Path>) -> bool {
        let _ = (external_id, file);
        false
    }

    /// Hook executed when switching between chat (structured) and terminal modes.
    fn on_mode_switch(&self, _external_id: &str, _cwd: &str, _to_terminal: bool) -> Result<()> {
        Ok(())
    }

    /// Best-effort Level-1 native session log clone + truncation for `session.rewind`.
    /// Returns the new cloned external session ID on success.
    fn clone_truncate_native_history(
        &self,
        _hub: &Hub,
        _info: &SessionInfo,
        _keep_user_turns: usize,
    ) -> Option<String> {
        None
    }
}

/// Frozen account identity resolved once at command-query entry before any cold probe.
/// Prevents queued `System` probes from drifting to newly activated accounts and prevents
/// `Account(id)` probes from silently falling back to another active account on deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandProbeIdentity {
    /// Host default process environment (never calls `accounts.resolve(..., None)`).
    System,
    /// Specific stored account ID (strictly validated; never falls back to another active account).
    Account(String),
}

/// Sub-trait 3: Short-lived non-session probes (models, dynamic model config, quota, cold skills, API key test).
pub trait AgentProbe: Send + Sync {
    fn probe_models<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        settings: &'a DaemonSettings,
        account_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::probe::ModelsProbe>>;

    /// Raw model probe executed inside `probe::models_detailed_for_agent` with the prepared `ProbeEnv`.
    fn probe_models_raw<'a>(
        &'a self,
        _settings: &'a DaemonSettings,
        _penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        None
    }

    /// Agent-specific pre-probe validation/preparation on `ProbeEnv` (e.g. Cursor OAuth host snapshot check).
    fn prepare_probe_env(
        &self,
        _hub: &Arc<Hub>,
        _penv: &mut crate::probe::ProbeEnv,
        _for_quota: bool,
    ) -> Result<()> {
        Ok(())
    }

    /// Raw account quota probe executed inside `probe::quota_for_agent` with the prepared `ProbeEnv`.
    /// Return `None` when this agent does not expose a unified account quota endpoint.
    fn probe_quota_raw<'a>(
        &'a self,
        _settings: &'a DaemonSettings,
        _penv: &'a crate::probe::ProbeEnv,
    ) -> Option<BoxFuture<'a, Result<crate::probe::Probe>>> {
        None
    }

    /// Optional error hook when a quota probe fails (e.g. Codex marking expired ChatGPT OAuth as NeedsLogin).
    fn on_quota_probe_error(&self, _hub: &Arc<Hub>, _account_id: &str, _err: &anyhow::Error) {}

    fn probe_model_config<'a>(
        &'a self,
        _hub: &'a Arc<Hub>,
        _model: &'a str,
        _cwd: &'a Path,
        _account_id: Option<&'a str>,
    ) -> Option<BoxFuture<'a, Result<Vec<ModelConfigOption>>>> {
        None
    }

    fn has_cold_commands_probe(&self) -> bool {
        false
    }

    fn probe_cold_commands<'a>(
        &'a self,
        _hub: &'a Arc<Hub>,
        _cwd: &'a str,
        _identity: CommandProbeIdentity,
    ) -> Option<BoxFuture<'a, Result<Vec<SlashCommand>>>> {
        None
    }

    fn test_api_key(&self, _cfg: &ApiKeyConfig) -> Option<Result<usize>> {
        None
    }
}

/// Sub-trait 4: Multi-account OAuth / API-key lifecycle, login specs, and declarative UI auth schema.
pub trait AgentAccountDriver: Send + Sync {
    fn oauth_isolation(&self) -> AccountIsolation;

    /// Capability flags describing supported auth/login flows for this agent.
    fn driver_capabilities(&self) -> AccountDriverCapabilities {
        AccountDriverCapabilities {
            oauth_isolation: self.oauth_isolation(),
            supports_oauth: true,
            supports_api_key: true,
            supports_device_auth: false,
            supports_interactive_login: true,
        }
    }

    /// Effective isolation mode for a given auth kind (API keys default to `Isolated`).
    fn effective_isolation(&self, auth_kind: AccountAuthKind) -> AccountIsolation {
        match auth_kind {
            AccountAuthKind::ApiKey => AccountIsolation::Isolated,
            AccountAuthKind::Oauth => self.oauth_isolation(),
        }
    }

    /// OS keyring matching rules for this agent's credentials (`None` if no OS keyring is managed).
    fn keyring_spec(&self) -> Option<&'static crate::keyring::KeyringSpec> {
        None
    }

    /// Whether in-app login writes directly to the global OS keyring despite an isolated `login-home`
    /// (so `LoginManager` must back up & restore the host keyring around login).
    fn login_writes_global_keyring(&self) -> bool {
        false
    }

    /// Declarative login flows & API key form specification consumed by the frontend.
    fn auth_schema(&self) -> AgentAuthSchema;

    /// Build launch environment variables, unset list, config dir, and auth method for `acc`.
    fn resolve_launch(&self, _mgr: &AccountManager, _acc: &StoredAccount) -> AccountLaunchSpec {
        AccountLaunchSpec::default()
    }

    /// Relative `(key, absolute_path)` credential files under `home_dir` for host snapshots.
    fn host_auth_paths(&self, _home_dir: &Path) -> Vec<(String, PathBuf)> {
        vec![]
    }

    /// Relative `(key, absolute_path)` credential files under a temporary `staging_home` after login.
    fn staging_auth_paths(&self, staging_home: &Path) -> Vec<(String, PathBuf)> {
        self.host_auth_paths(staging_home)
    }

    /// Capture SQLite credential rows under `home_dir` (empty for file/keyring-only agents).
    fn take_db_rows(&self, _home_dir: &Path) -> Result<Vec<DbRow>> {
        Ok(vec![])
    }

    /// Restore SQLite credential rows under `home_dir` (no-op for file/keyring-only agents).
    fn restore_db_rows(&self, _home_dir: &Path, _rows: &[DbRow]) -> Result<()> {
        Ok(())
    }

    /// Hook invoked right after restoring a host snapshot (e.g. clearing stale CLI config cache).
    fn after_host_snapshot_restored(&self, _home_dir: &Path, _snap: &SnapshotBundle) {}

    /// Validate a stored host snapshot before activating it onto the host.
    fn validate_host_snapshot_for_activate(&self, _snap: &SnapshotBundle) -> Result<()> {
        Ok(())
    }

    /// Return false if a live host snapshot must not be written back into the previously active account on swap-out.
    fn is_host_snapshot_saveable(&self, _snap: &SnapshotBundle) -> bool {
        true
    }

    /// Optional side-effect right after capturing a snapshot (e.g. running `whoami` while staging home exists).
    fn on_snapshot_captured(
        &self,
        _mgr: &AccountManager,
        _snap: &SnapshotBundle,
        _home: Option<&Path>,
    ) {
    }

    /// Extract identity fields (email, account_key, plan, workspace) from a host snapshot bundle.
    fn parse_host_identity(
        &self,
        _mgr: &AccountManager,
        _snap: &SnapshotBundle,
    ) -> AccountIdentity {
        AccountIdentity::default()
    }

    /// Extract identity fields from an isolated profile home directory after in-app login.
    fn parse_profile_dir_identity(&self, _dir: &Path) -> AccountIdentity {
        AccountIdentity::default()
    }

    /// Enrich an `AccountProfileView` before returning it (e.g. Codex `actual`, Cursor snapshot health).
    fn enrich_view(
        &self,
        _mgr: &AccountManager,
        _acc: &StoredAccount,
        _view: &mut AccountProfileView,
    ) {
    }

    /// Host environment variables reported as `envOverride` in `ToolNativeStatus`.
    fn native_env_override_vars(&self) -> &'static [&'static str] {
        &[]
    }

    /// Optional localized detail shown when `envOverride` is present in `probe_native_status_default`.
    fn native_env_override_detail(&self) -> Option<(String, ErrorDetail)> {
        None
    }

    /// Inspect host native CLI login state and match against stored accounts.
    fn probe_native_status(
        &self,
        mgr: &AccountManager,
        agent: &AgentId,
        accounts: &[StoredAccount],
        active_id: Option<&str>,
    ) -> ToolNativeStatus {
        mgr.probe_native_status_default(agent, self, accounts, active_id)
    }

    /// Capture the host's current native CLI login into a new account (invoked under `HostLockGuard`).
    fn capture_host(
        &self,
        mgr: &AccountManager,
        host: &HostLockGuard<'_>,
        agent: &AgentId,
        _new_id: &str,
        _source: Option<&str>,
    ) -> Result<CapturedAccount> {
        mgr.capture_host_default(host, agent, self)
    }

    /// Hook called when saving or importing an account profile (e.g. writing isolated `config.toml` / `auth.json`).
    fn on_profile_saved(
        &self,
        _mgr: &AccountManager,
        _acc: &StoredAccount,
        _profile_home: &Path,
        _is_import: bool,
    ) -> Result<()> {
        Ok(())
    }

    /// Hook called right before an isolated account's `profile_home` is deleted (e.g. cleaning up
    /// OS Keychain entries keyed by `profile_home`).
    fn on_profile_deleted(&self, _profile_home: &Path) {}

    /// Relative files under `profile_home` included in `export_bundle` for isolated profiles.
    fn exportable_profile_files(&self, _auth_kind: AccountAuthKind) -> &'static [&'static str] {
        &[]
    }

    /// Dynamic discovery of relative files under `profile_home` included in `export_bundle`.
    /// Defaults to `exportable_profile_files(auth_kind)`.
    fn discover_exportable_profile_files(
        &self,
        _profile_home: &Path,
        auth_kind: AccountAuthKind,
    ) -> Vec<String> {
        self.exportable_profile_files(auth_kind)
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    /// Optional custom default label when creating an API key account with no email or provider name.
    fn default_api_key_label(&self) -> Option<&'static str> {
        None
    }

    /// Whether `pick_label` prefers `"{agent} ({plan})"` for API key accounts when `email` is absent.
    fn prefer_plan_in_api_key_label(&self) -> bool {
        false
    }

    /// Copy/migrate native session history into `to_acc`'s isolated profile home.
    fn copy_session_history(
        &self,
        _mgr: &AccountManager,
        _from_id: Option<&str>,
        _src_file: Option<&Path>,
        _to_acc: &StoredAccount,
        _external_id: &str,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Default login mode when `agents.accounts.loginStart` omits `mode`.
    fn default_login_mode(&self) -> &'static str {
        "interactive"
    }

    /// Prepare an isolated staging directory before spawning an in-app login process.
    fn prepare_login_staging(&self, _staging_dir: &Path) -> Result<()> {
        Ok(())
    }

    /// Build CLI arguments, transport (`Piped` vs `Pty`), and login-specific env overrides.
    fn login_command(&self, _mode: &str, _staging_dir: Option<&Path>) -> LoginCommandSpec {
        LoginCommandSpec {
            args: vec!["login".into()],
            transport: LoginTransport::Pty,
            env_set: vec![],
            env_unset: vec![],
        }
    }

    /// Verify that an isolated login process produced the expected credential file(s) in `staging_dir`.
    fn has_isolated_login_credentials(&self, _staging_dir: &Path) -> bool {
        true
    }

    /// Validate a captured host-active login snapshot before saving it.
    fn validate_login_snapshot(&self, _snap: &SnapshotBundle) -> Result<()> {
        Ok(())
    }

    /// Pre-switch validation before switching a session to `target` (e.g. Cursor clean OAuth snapshot check).
    fn validate_before_switch(&self, _accounts: &AccountManager, _target: &StoredAccount) -> Result<()> {
        Ok(())
    }

    /// Attempt to copy/preserve native session history when switching accounts on an active session.
    fn preserve_history_on_switch(
        &self,
        _accounts: &AccountManager,
        _cur: &SessionInfo,
        _to_acc: &StoredAccount,
        _external_id: &str,
    ) -> bool {
        false
    }

    /// Whether `agents.accounts.convert` is supported for this agent.
    #[allow(dead_code)]
    fn supports_convert(&self) -> bool {
        false
    }

    /// Post-capture enrichment hook (e.g. Cursor API key identity/quota verification).
    fn post_capture(
        &self,
        _accounts: &AccountManager,
        _view: &mut AccountProfileView,
        _label: Option<&str>,
    ) {
    }

    /// Pre-save credential verification hook; returns optional verified payload passed to `post_save`.
    fn verify_before_save(
        &self,
        _req: &mut crate::accounts::SaveAccountRequest,
    ) -> Result<Option<Value>> {
        Ok(None)
    }

    /// Post-save cache hook receiving the payload returned by `verify_before_save`.
    fn post_save(
        &self,
        _accounts: &AccountManager,
        _view: &AccountProfileView,
        _verified: Option<Value>,
    ) {
    }

    /// Convert an account profile between `oauth` and `apiKey` auth kinds when supported.
    fn convert_auth(
        &self,
        _accounts: &AccountManager,
        _account_id: &str,
        _to: AccountAuthKind,
    ) -> Result<AccountProfileView> {
        Err(AppError::unsupported(
            "account.convertCodexOnly",
            "Only Codex accounts can be converted",
        )
        .into())
    }
}

/// Sub-trait 5: Multi-provider credential store (OpenCode / Pi).
pub trait AgentProviderAuth: Send + Sync {
    fn summary_counts(&self) -> (usize, Option<String>);

    fn list(
        &self,
        logins: Vec<yi_proto::AccountLoginUpdate>,
    ) -> Result<yi_proto::ProviderAuthSummary>;

    fn save_key(
        &self,
        settings: &DaemonSettings,
        provider_id: &str,
        api_key: &str,
        label: Option<&str>,
        active: bool,
    ) -> Result<()>;

    fn switch_credential(
        &self,
        settings: &DaemonSettings,
        provider_id: &str,
        credential_id: &str,
    ) -> Result<()>;

    fn remove_credential(
        &self,
        settings: &DaemonSettings,
        provider_id: &str,
        credential_id: &str,
    ) -> Result<()>;

    fn export_credentials(
        &self,
        settings: &DaemonSettings,
        provider_id: Option<&str>,
    ) -> Result<String>;

    fn import_credentials(&self, settings: &DaemonSettings, bundle: &str) -> Result<usize>;

    fn prepare_login(
        &self,
        provider_id: &str,
        method: &str,
        answers: &std::collections::BTreeMap<String, String>,
    ) -> Result<crate::provider_auth::ProviderLoginLaunch>;

    fn inspect_login_line(
        &self,
        clean: &str,
        low: &str,
        has_code: bool,
    ) -> crate::provider_auth::LoginOutputAction {
        let _ = (clean, low, has_code);
        crate::provider_auth::LoginOutputAction::default()
    }
}

/// Sub-trait 6: Local `SKILL.md` discovery, command classification, and isolated account skill linking.
#[allow(dead_code)]
pub trait AgentSkills: Send + Sync {
    fn repo_skill_dirs(&self) -> &'static [&'static str];
    fn user_skill_dirs(&self, config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf>;

    /// Optional profile config directory when running under an isolated multi-account profile.
    fn skill_config_dir(&self, _accounts: &AccountManager, _eff_acc: Option<&str>) -> Option<PathBuf> {
        None
    }

    fn classify_commands(
        &self,
        cmds: &mut [SlashCommand],
        cwd: &Path,
        config_dir: Option<&Path>,
        host_home: &Path,
    );

    /// Scan local `SKILL.md` entries for this agent in `cwd` and user skill directories.
    fn scan_local_skills(
        &self,
        cwd: &Path,
        config_dir: Option<&Path>,
        host_home: &Path,
    ) -> Vec<crate::skills::LocalSkill>;
}

/// Sub-trait 7: Usage statistics & local token-log collection source.
pub trait AgentStatsSource: Send + Sync {
    #[allow(dead_code)]
    fn uses_local_logs_for_tokens(&self) -> bool {
        false
    }

    /// Whether local logs already include authoritative USD cost (so `usage_log.cost_usd` is skipped).
    fn records_usd_cost_in_local_logs(&self) -> bool {
        false
    }

    /// Whether local transcript logs only cover a suffix of a session (e.g. Antigravity partial transcripts).
    fn uses_partial_transcript_coverage(&self) -> bool {
        false
    }

    /// Collect token/cost usage records from this agent's local logs/DB for `stats.usage`.
    /// Return `None` when this agent has no local log source (falls back to daemon `usage_log`).
    fn collect_local_usage(
        &self,
        _ctx: &crate::stats::LocalUsageContext<'_>,
    ) -> Option<crate::stats::LocalUsageBatch> {
        None
    }
}

/// Sub-trait 8: Subagent disk log inspection and live task refresh.
pub trait AgentSubagentLog: Send + Sync {
    /// Whether in-memory captured subagent events take precedence over disk logs (Codex).
    fn prefer_memory_over_disk(&self) -> bool {
        false
    }

    /// Default display source label when serving from in-memory events.
    fn memory_source_label(&self, _task_id: &str) -> Option<String> {
        None
    }

    /// Read structured subagent activity from disk for `session.taskEvents`.
    fn read_disk_log(
        &self,
        info: &SessionInfo,
        data_dir: Option<&Path>,
        task_id: &str,
        output_file: Option<&str>,
        max_events: usize,
    ) -> Option<crate::history::SubagentDiskLog>;
}

// ---------- Core AiAgent Facade Trait ----------

/// Unified interface implemented by every built-in AI agent and dynamically instantiated custom ACP agent.
pub trait AiAgent: Send + Sync {
    fn id(&self) -> &AgentId;
    fn display_name(&self) -> &str;
    /// Legacy `ToolKind` mapping (used strictly inside compatibility & Stage 2–4 bridge layers;
    /// never matched on inside `hub/`).
    fn legacy_tool_kind(&self) -> Option<ToolKind>;

    /// Whether this agent is currently enabled in `settings` (always true for built-ins; follows `AcpAgentConfig.enabled` for custom ACP).
    fn is_enabled(&self, _settings: &DaemonSettings) -> bool {
        true
    }

    fn capabilities(&self, settings: &DaemonSettings) -> AgentCapabilities;
    fn permission_modes(&self, mode: SessionMode) -> &'static [&'static str];

    /// Extra platform-specific install directories to merge into the daemon PATH.
    fn common_install_dirs(&self, _home: &Path) -> Vec<PathBuf> {
        vec![]
    }

    /// Clear any per-binary cached CLI flag probes (called after an agent CLI upgrade).
    fn forget_probes(&self) {}

    /// Native rules / memory files or directories for `memory.scan_import` discovery.
    fn native_memory_sources(
        &self,
        _project_root: Option<&Path>,
        _home: &Path,
    ) -> Vec<NativeMemorySource> {
        vec![]
    }

    /// Default executable names searched on PATH in priority order.
    fn binary_names(&self) -> &'static [&'static str] {
        &[]
    }

    /// Resolve the executable path to spawn, returning a localized `AppError` when missing/disabled.
    fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf>;

    /// Probe availability, path, version, and capabilities for `agents.detect` / `hello`.
    fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo;

    /// Inject MCP servers into CLI args and/or return protocol-level ACP MCP server JSON definitions.
    fn inject_mcp(&self, servers: &[McpServerConfig], extra_args: &mut Vec<String>) -> Vec<Value>;

    /// Optional text fallback when an agent CLI cannot render inline MCP `image` content blocks
    /// (returns `Some(hint)` to replace inline image blocks with a path-based read instruction).
    fn mcp_image_fallback_hint(&self, _path: &Path, _for_computer_use: bool) -> Option<String> {
        None
    }

    /// Validate agent-specific constraints before creating a session (e.g. enabled flag, terminal support).
    fn validate_create(&self, mode: SessionMode, settings: &DaemonSettings) -> Result<()> {
        let caps = self.capabilities(settings);
        if mode == SessionMode::Terminal && !caps.terminal {
            return Err(AppError::unsupported(
                "acp.terminalUnsupported",
                format!("{} supports chat mode only", self.display_name()),
            )
            .into());
        }
        Ok(())
    }

    /// Pre-launch preparation hook called by `Hub::spec_for`.
    fn prepare_launch(&self, _ctx: &mut LaunchContext<'_>) -> Result<()> {
        Ok(())
    }

    /// Pre-send validation hook called before delivering a message (e.g. Cursor OAuth host cleanliness).
    fn pre_send_check(&self, _hub: &Hub, _info: &SessionInfo) -> Result<()> {
        Ok(())
    }

    /// Launch the structured (chat) adapter tokio task.
    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>);

    /// Whether a message sent while busy can be steered mid-turn instead of queued in Hub.
    fn supports_mid_turn_steer(&self, status: SessionStatus, text: &str, has_images: bool) -> bool {
        let caps = self.capabilities(&DaemonSettings::default()).mid_turn_steer;
        if !caps.supported {
            return false;
        }
        if status == SessionStatus::WaitingPermission && !caps.allow_while_waiting_perm {
            return false;
        }
        if text.trim_start().starts_with('/') && !caps.allow_slash {
            return false;
        }
        if !caps.allow_images && (has_images || text.trim().is_empty()) {
            return false;
        }
        true
    }

    /// Classify leading slash commands and handoff deferral semantics.
    fn classify_slash_input(&self, text: &str, is_skill: bool) -> SlashDecision {
        let slash_cmd = crate::hub::deliver::leading_slash_token(text);
        let leading_slash = slash_cmd.is_some();
        let control = slash_cmd.is_some_and(|name| {
            crate::hub::deliver::is_always_control_slash(name)
                || (crate::hub::deliver::is_meta_control_slash(name) && !is_skill)
        });
        SlashDecision {
            is_control_slash: control,
            defer_handoff: leading_slash,
            allow_handoff_on_compact: false,
        }
    }

    /// Whether changing permission mode on a running session requires restarting the child process.
    fn requires_restart_on_perm_change(
        &self,
        launched_mode: &str,
        next_mode: &str,
        settings: &DaemonSettings,
    ) -> bool {
        match self.capabilities(settings).bypass_restart {
            BypassRestartPolicy::Never => false,
            BypassRestartPolicy::OnEnter => next_mode == "bypass" && launched_mode != "bypass",
            BypassRestartPolicy::OnToggle => (next_mode == "bypass") != (launched_mode == "bypass"),
        }
    }

    /// Whether resuming an existing session should carry an `account_handoff` digest fallback.
    fn needs_resume_account_handoff(&self, _has_account: bool) -> bool {
        false
    }

    /// Whether `resume_fallback` should inject a portable conversation digest for a fresh fallback session.
    fn needs_resume_fallback_digest(&self) -> bool {
        false
    }

    /// Extra launch fingerprint contribution (e.g. custom ACP agent configuration hash).
    fn extra_launch_fingerprint(&self, _settings: &DaemonSettings, _perm_mode: &str) -> Option<String> {
        None
    }

    /// Whether a `DaemonSettings` update invalidated this agent's launch configuration.
    fn settings_changed(
        &self,
        old: &DaemonSettings,
        new: &DaemonSettings,
        perm_mode: &str,
    ) -> bool {
        self.extra_launch_fingerprint(old, perm_mode) != self.extra_launch_fingerprint(new, perm_mode)
    }

    /// Usage table bucket key (`"claude"`, `"acp:copilot"`, ...).
    fn usage_bucket_key(&self) -> String {
        self.id().as_str().to_string()
    }

    /// Built-in slash commands to return when no live/cached list exists (e.g. Codex).
    fn default_slash_commands(&self) -> Vec<SlashCommand> {
        vec![]
    }

    /// Refresh hook run when a client subscribes to an idle/stopped session (e.g. Qoder disk task list).
    fn on_subscribe_refresh(&self, _hub: &Hub, _rt: &Arc<SessionRt>, _gen: u64) {}

    /// Synchronize a native disk-backed task plan directory into the session's `Plan` event stream.
    fn sync_native_plan_dir(&self, _hub: &Hub, _id: &str, _gen: u64, _config_dir: &Path) -> bool {
        false
    }

    /// Model catalog, effort, and dynamic model-config policy.
    fn model_policy(&self) -> &dyn AgentModelPolicy;

    /// Native status-line command reuse (e.g. Claude `~/.claude/settings.json`).
    fn native_statusline(&self, _info: &SessionInfo, _st: &StatusLineSettings) -> Option<NativeStatusLineSpec> {
        None
    }

    /// Optional transcript path for status-line payload JSON.
    fn statusline_transcript_path(&self, _info: &SessionInfo) -> Option<PathBuf> {
        None
    }

    /// CLI arguments for running a one-shot prompt via stdin (e.g. background worktree branch naming).
    fn oneshot_prompt_args(&self) -> Option<Vec<String>> {
        None
    }

    // ---- 8 Cohesive Domain Capability Sub-Traits ----
    fn terminal(&self) -> Option<&dyn AgentTerminal> {
        None
    }
    fn history(&self) -> Option<&dyn AgentHistory> {
        None
    }
    fn probe(&self) -> Option<&dyn AgentProbe> {
        None
    }
    fn accounts(&self) -> Option<&dyn AgentAccountDriver> {
        None
    }
    fn provider_auth(&self) -> Option<&dyn AgentProviderAuth> {
        None
    }
    fn skills(&self) -> Option<&dyn AgentSkills> {
        None
    }
    fn stats(&self) -> Option<&dyn AgentStatsSource> {
        None
    }
    fn subagent_logs(&self) -> Option<&dyn AgentSubagentLog> {
        None
    }
}

// ---------- AgentRegistry (Single Source of Truth + Instance-Scoped Detection Cache) ----------

#[derive(Default)]
struct DetectCache {
    generation: u64,
    settings_fp: String,
    entries: Option<Vec<AgentInfo>>,
}

fn detect_settings_fingerprint(settings: &DaemonSettings) -> String {
    serde_json::to_string(&(&settings.tools, &settings.agents, &settings.acp_agents))
        .unwrap_or_default()
}

pub struct AgentRegistry {
    builtins_ordered: Vec<Arc<dyn AiAgent>>,
    builtins_by_id: HashMap<String, Arc<dyn AiAgent>>,
    detect_cache: Mutex<DetectCache>,
}

impl AgentRegistry {
    /// Construct a registry initialized with persisted per-agent metadata from `Store`.
    pub fn from_store(store: &crate::store::Store) -> Self {
        let opencode_efforts_swept = store
            .meta_get(opencode::META_EFFORTS_SWEPT)
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        Self::new(opencode_efforts_swept)
    }

    pub fn new(opencode_efforts_swept: bool) -> Self {
        let builtins_ordered: Vec<Arc<dyn AiAgent>> = vec![
            Arc::new(claude::ClaudeAgent::new()),
            Arc::new(codex::CodexAgent::new()),
            Arc::new(cursor::CursorAgent::new()),
            Arc::new(kiro::KiroAgent::new()),
            Arc::new(qoder::QoderAgent::new()),
            Arc::new(codebuddy::CodebuddyAgent::new()),
            Arc::new(antigravity::AntigravityAgent::new()),
            Arc::new(opencode::OpencodeAgent::new(opencode_efforts_swept)),
            Arc::new(pi::PiAgent::new()),
            Arc::new(github_copilot::GithubCopilotAgent::new()),
            Arc::new(kimi::KimiAgent::new()),
            Arc::new(trae::TraeAgent::new()),
            Arc::new(goose::GooseAgent::new()),
            Arc::new(amp::AmpAgent::new()),
            Arc::new(devin::DevinAgent::new()),
            Arc::new(grok::GrokAgent::new()),
        ];
        let mut builtins_by_id = HashMap::with_capacity(builtins_ordered.len());
        for agent in &builtins_ordered {
            builtins_by_id.insert(agent.id().as_str().to_string(), agent.clone());
        }
        Self {
            builtins_ordered,
            builtins_by_id,
            detect_cache: Mutex::new(DetectCache::default()),
        }
    }

    /// Ordered slice of all built-in AI agents.
    pub fn builtins(&self) -> &[Arc<dyn AiAgent>] {
        &self.builtins_ordered
    }

    /// Borrow a registered built-in AI agent by `AgentId` without needing `DaemonSettings`.
    pub fn builtin(&self, id: &AgentId) -> Option<&Arc<dyn AiAgent>> {
        self.builtins_by_id.get(id.as_str())
    }

    /// Register an extra built-in AI agent in tests to verify open-closed extensibility.
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn with_extra_builtin(mut self, agent: Arc<dyn AiAgent>) -> Self {
        self.builtins_by_id
            .insert(agent.id().as_str().to_string(), agent.clone());
        self.builtins_ordered.push(agent);
        self
    }

    /// Resolve a built-in or user-configured custom ACP agent (`"acp:<slug>"`) by `AgentId`.
    pub fn resolve(&self, id: &AgentId, settings: &DaemonSettings) -> Option<Arc<dyn AiAgent>> {
        if let Some(builtin) = self.builtins_by_id.get(id.as_str()) {
            return Some(builtin.clone());
        }
        if let Some(slug) = id.custom_acp_slug() {
            let cfg = crate::acp_agents::find(settings, slug)?;
            return custom_acp::CustomAcpAgent::try_new(cfg.clone()).map(|a| Arc::new(a) as Arc<dyn AiAgent>);
        }
        None
    }

    /// Resolve by raw ID string (accepting both `"acp:copilot"` and legacy `("acp", Some("copilot"))`).
    pub fn resolve_raw(
        &self,
        raw: &str,
        legacy_acp_id: Option<&str>,
        settings: &DaemonSettings,
    ) -> Option<Arc<dyn AiAgent>> {
        let id = AgentId::from_legacy_pair(raw, legacy_acp_id).ok()?;
        self.resolve(&id, settings)
    }

    /// Resolve the AI agent backing a `SessionInfo` (`None` for non-AI sessions `Shell`/`Files`/`Browser`).
    pub fn resolve_session(
        &self,
        info: &SessionInfo,
        settings: &DaemonSettings,
    ) -> Option<Arc<dyn AiAgent>> {
        let id = info.agent_id()?;
        self.resolve(&id, settings)
    }

    /// Resolve from legacy `(ToolKind, Option<&str>)`.
    pub fn resolve_legacy(
        &self,
        tool: ToolKind,
        acp_agent_id: Option<&str>,
        settings: &DaemonSettings,
    ) -> Option<Arc<dyn AiAgent>> {
        let id = AgentId::from_tool_kind(tool, acp_agent_id)?;
        self.resolve(&id, settings)
    }

    /// Return all built-in agents followed by all configured custom ACP agents.
    pub fn all(&self, settings: &DaemonSettings) -> Vec<Arc<dyn AiAgent>> {
        let mut out = self.builtins_ordered.clone();
        out.extend(
            settings
                .acp_agents
                .iter()
                .filter_map(|cfg| custom_acp::CustomAcpAgent::try_new(cfg.clone()))
                .map(|a| Arc::new(a) as Arc<dyn AiAgent>),
        );
        out
    }

    /// Aggregated platform-specific install directories across all registered built-in agents.
    pub fn common_install_dirs(&self, home: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for agent in &self.builtins_ordered {
            out.extend(agent.common_install_dirs(home));
        }
        out
    }

    /// Drop cached detection results (called when settings change or an agent upgrades).
    /// Always O(1): bumps generation so any in-flight subprocess probe cannot write stale results back.
    pub fn invalidate_detect_cache(&self) {
        let mut g = self.detect_cache.lock().unwrap();
        g.generation = g.generation.wrapping_add(1);
        g.entries = None;
    }

    /// Detect all built-in and configured custom ACP agents (cached per registry instance),
    /// overlaid with live account / provider-auth summaries.
    ///
    /// Never holds `detect_cache` across subprocess execution so `invalidate_detect_cache()`
    /// never blocks async Tokio workers, and uses a generation counter + settings fingerprint
    /// to prevent stale probes from polluting the cache.
    pub fn detect(
        &self,
        settings: &DaemonSettings,
        accounts: &AccountManager,
        refresh: bool,
    ) -> Vec<AgentInfo> {
        let fp = detect_settings_fingerprint(settings);
        let (cached, start_gen) = {
            let mut g = self.detect_cache.lock().unwrap();
            if refresh {
                // Bump generation and clear cached entries up front so an earlier in-flight
                // `refresh == false` probe cannot overwrite this refresh when it finishes later.
                g.generation = g.generation.wrapping_add(1);
                g.entries = None;
                (None, g.generation)
            } else if g.settings_fp == fp {
                if let Some(entries) = g.entries.clone() {
                    (Some(entries), g.generation)
                } else {
                    (None, g.generation)
                }
            } else {
                (None, g.generation)
            }
        };
        let mut list = match cached {
            Some(entries) => entries,
            None => {
                if refresh {
                    crate::tools::invalidate_tool_version_cache();
                }
                let all_agents = self.all(settings);
                let total = all_agents.len();
                let detected: Vec<AgentInfo> = if total <= 1 {
                    all_agents
                        .into_iter()
                        .map(|agent| agent.detect_info(settings))
                        .collect()
                } else {
                    // Bound concurrent CLI `--version` spawns so low-core VMs do not thrash disk I/O
                    // launching 15+ large executables simultaneously on cold boot.
                    let workers = std::thread::available_parallelism()
                        .map(|n| n.get().clamp(2, 6))
                        .unwrap_or(4)
                        .min(total);
                    let next_idx = std::sync::atomic::AtomicUsize::new(0);
                    let agents_ref = &all_agents;
                    let next_ref = &next_idx;
                    let mut indexed: Vec<(usize, AgentInfo)> = std::thread::scope(|s| {
                        let handles: Vec<_> = (0..workers)
                            .map(|_| {
                                s.spawn(move || {
                                    let mut local = Vec::new();
                                    loop {
                                        let i = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        if i >= agents_ref.len() {
                                            break;
                                        }
                                        local.push((i, agents_ref[i].detect_info(settings)));
                                    }
                                    local
                                })
                            })
                            .collect();
                        let mut out = Vec::with_capacity(total);
                        for h in handles {
                            if let Ok(part) = h.join() {
                                out.extend(part);
                            }
                        }
                        out
                    });
                    indexed.sort_by_key(|(i, _)| *i);
                    indexed.into_iter().map(|(_, info)| info).collect()
                };
                let mut g = self.detect_cache.lock().unwrap();
                if g.generation == start_gen {
                    g.settings_fp = fp;
                    g.entries = Some(detected.clone());
                }
                detected
            }
        };
        for info in &mut list {
            if let Some(agent) = self.resolve(&info.id, settings) {
                if let Some(pa) = agent.provider_auth() {
                    let (cnt, active_label) = pa.summary_counts();
                    info.account_count = cnt;
                    info.active_account_id = None;
                    info.active_account_label = active_label;
                } else if agent.accounts().is_some() {
                    let (cnt, active_id, active_label) = accounts.summary(agent.id());
                    info.account_count = cnt;
                    info.active_account_id = active_id;
                    info.active_account_label = active_label;
                }
            }
        }
        list
    }

    /// Project an already-detected `AgentInfo` list + non-AI workspace entries (`Shell`/`Files`/`Browser`)
    /// into legacy `Vec<ToolInfo>` without repeating account / provider-auth summary queries.
    pub fn legacy_tools_from_detected(
        &self,
        detected: &[AgentInfo],
        settings: &DaemonSettings,
    ) -> Vec<ToolInfo> {
        let mut by_kind: HashMap<ToolKind, &AgentInfo> = HashMap::new();
        let mut any_custom_acp_available = false;
        for info in detected {
            if info.custom {
                if info.enabled && info.available {
                    any_custom_acp_available = true;
                }
            } else if let Some(k) = info.id.to_tool_kind() {
                by_kind.insert(k, info);
            }
        }
        ToolKind::ALL
            .into_iter()
            .map(|kind| {
                if let Some(a) = by_kind.get(&kind) {
                    ToolInfo {
                        kind,
                        available: a.available,
                        path: a.path.clone(),
                        version: a.version.clone(),
                        structured: a.capabilities.structured,
                        oauth_isolation: a.oauth_isolation,
                        account_count: a.account_count,
                        active_account_id: a.active_account_id.clone(),
                        active_account_label: a.active_account_label.clone(),
                    }
                } else if kind == ToolKind::Acp {
                    ToolInfo {
                        kind,
                        available: any_custom_acp_available,
                        path: None,
                        version: None,
                        structured: true,
                        oauth_isolation: AccountIsolation::HostActive,
                        account_count: 0,
                        active_account_id: None,
                        active_account_label: None,
                    }
                } else {
                    let path = SessionKind::from_tool_kind(kind, None)
                        .ok()
                        .and_then(|sk| crate::tools::resolve_non_ai_program(&sk, settings));
                    ToolInfo {
                        kind,
                        available: path.is_some(),
                        path: path.filter(|_| kind.has_process()).map(|p| p.display().to_string()),
                        version: None,
                        structured: false,
                        oauth_isolation: AccountIsolation::HostActive,
                        account_count: 0,
                        active_account_id: None,
                        active_account_label: None,
                    }
                }
            })
            .collect()
    }

    /// Project unified `AgentInfo` + non-AI workspace entries (`Shell`/`Files`/`Browser`) into legacy `Vec<ToolInfo>`.
    pub fn legacy_tools(
        &self,
        settings: &DaemonSettings,
        accounts: &AccountManager,
        refresh: bool,
    ) -> Vec<ToolInfo> {
        let detected = self.detect(settings, accounts, refresh);
        self.legacy_tools_from_detected(&detected, settings)
    }

    /// Project custom ACP entries from an already-detected `AgentInfo` list into legacy `Vec<AcpAgentInfo>`.
    pub fn legacy_acp_agents_from_detected(&self, detected: &[AgentInfo]) -> Vec<AcpAgentInfo> {
        detected
            .iter()
            .filter(|a| a.custom)
            .filter_map(|a| {
                let slug = a.id.custom_acp_slug()?.to_string();
                Some(AcpAgentInfo {
                    id: slug,
                    name: a.display_name.clone(),
                    enabled: a.enabled,
                    available: a.available,
                    path: a.path.clone(),
                    version: a.version.clone(),
                    color: a.color.clone(),
                    login_hint: a.login_hint.clone(),
                })
            })
            .collect()
    }

    /// Project custom ACP entries from unified detection into legacy `Vec<AcpAgentInfo>`.
    pub fn legacy_acp_agents(
        &self,
        settings: &DaemonSettings,
        accounts: &AccountManager,
        refresh: bool,
    ) -> Vec<AcpAgentInfo> {
        let detected = self.detect(settings, accounts, refresh);
        self.legacy_acp_agents_from_detected(&detected)
    }

    /// Clear cached per-binary CLI flag probes across all registered built-in agents.
    pub fn forget_probes(&self) {
        for agent in &self.builtins_ordered {
            agent.forget_probes();
        }
    }

    /// Permission modes supported by `agent_id` in `mode` (single source of truth).
    pub fn permission_modes_for(
        &self,
        agent_id: &AgentId,
        mode: SessionMode,
        settings: &DaemonSettings,
    ) -> &'static [&'static str] {
        self.resolve(agent_id, settings)
            .map(|a| a.permission_modes(mode))
            .unwrap_or(&[])
    }

    /// Return all built-in + enabled custom ACP agent IDs that support MCP (consumed by Bot config validation).
    #[allow(dead_code)]
    pub fn mcp_supported_ids(&self, settings: &DaemonSettings) -> Vec<String> {
        self.all(settings)
            .into_iter()
            .filter(|a| a.is_enabled(settings) && a.capabilities(settings).mcp)
            .map(|a| a.id().as_str().to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{AccountManager, SaveAccountRequest};
    use crate::probe::{Probe, ProbeEnv, QuotaInfo, QuotaWindow};
    use crate::stats::{LocalUsageBatch, LocalUsageContext, Rec, UsageQuery};
    use crate::store::Store;
    use serde_json::json;

    /// Synthetic 10th built-in AI agent NOT present in `ToolKind`, proving true OCP across
    /// `AgentRegistry`, `AccountManager`, `probe::quotas_for_registry`, and `stats::usage_with_registry`.
    struct AcmeAgent {
        id: AgentId,
        quota_enabled: bool,
        structured_modes: &'static [&'static str],
        policy: StandardModelPolicy,
    }

    impl AcmeAgent {
        fn new() -> Self {
            Self::with_id("acme-agent", true)
        }

        fn with_id(raw: &'static str, quota_enabled: bool) -> Self {
            let id = AgentId::builtin(raw);
            Self {
                policy: StandardModelPolicy {
                    agent: id.clone(),
                    effort: true,
                },
                id,
                quota_enabled,
                structured_modes: &["default", "bypass"],
            }
        }

        fn terminal_only(raw: &'static str) -> Self {
            let mut a = Self::with_id(raw, false);
            a.structured_modes = &[];
            a
        }
    }

    impl AgentAccountDriver for AcmeAgent {
        fn oauth_isolation(&self) -> AccountIsolation {
            AccountIsolation::Isolated
        }

        fn auth_schema(&self) -> AgentAuthSchema {
            AgentAuthSchema {
                isolation_chip_key: Some("chipIsolated".into()),
                api_key_form: Some(ApiKeyFormSpec {
                    key: ApiKeyFieldSpec {
                        label: Some("ACME_API_KEY".into()),
                        placeholder: Some("acme-...".into()),
                        env: Some("ACME_API_KEY".into()),
                        title_key: None,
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
                ..Default::default()
            }
        }

        fn resolve_launch(&self, _mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
            let mut spec = AccountLaunchSpec::default();
            if let Some(cfg) = &acc.api_config {
                if !cfg.api_key.trim().is_empty() {
                    spec.env
                        .insert("ACME_API_KEY".into(), cfg.api_key.trim().to_string());
                }
            }
            spec
        }
    }

    impl AgentProbe for AcmeAgent {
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
            _settings: &'a DaemonSettings,
            _penv: &'a ProbeEnv,
        ) -> Option<BoxFuture<'a, Result<Probe>>> {
            Some(Box::pin(async {
                Ok(Probe {
                    models: vec![ModelOption {
                        id: "acme-1".into(),
                        name: "Acme 1".into(),
                        description: "Synthetic OCP model".into(),
                        resolved: String::new(),
                        efforts: vec!["low".into(), "high".into()],
                        default_effort: "high".into(),
                    }],
                    ..Default::default()
                })
            }))
        }

        fn probe_quota_raw<'a>(
            &'a self,
            _settings: &'a DaemonSettings,
            penv: &'a ProbeEnv,
        ) -> Option<BoxFuture<'a, Result<Probe>>> {
            let email = penv
                .identity
                .email
                .clone()
                .unwrap_or_else(|| "dev@acme.test".into());
            Some(Box::pin(async move {
                let q = QuotaInfo {
                    account: json!({ "email": email, "plan": "Acme Pro" }),
                    windows: vec![QuotaWindow {
                        label: "Monthly".into(),
                        label_key: Some("quota.monthly".into()),
                        label_params: None,
                        used_percent: json!(25.0),
                        resets_at: Value::Null,
                        detail: Some("250 / 1000".into()),
                        detail_i18n: None,
                    }],
                    note: None,
                    note_detail: None,
                }
                .to_value();
                Ok(Probe {
                    quota: Some(q),
                    ..Default::default()
                })
            }))
        }
    }

    impl AgentStatsSource for AcmeAgent {
        fn uses_local_logs_for_tokens(&self) -> bool {
            true
        }

        fn collect_local_usage(&self, ctx: &LocalUsageContext<'_>) -> Option<LocalUsageBatch> {
            let ts = ctx.since_ms + 1_000;
            Some(LocalUsageBatch {
                items: vec![(
                    Rec {
                        ts,
                        model: "acme-1".into(),
                        usage: Usage {
                            input_tokens: 1200,
                            output_tokens: 300,
                            cache_read_tokens: 50,
                            cache_write_tokens: 0,
                            cost_usd: 0.05,
                            credits: 0.0,
                        },
                        key: Some("acme-msg-1".into()),
                        is_message: true,
                    },
                    "/tmp/acme-repo".into(),
                    "acme-sess-1".into(),
                )],
                partial_first_ts: HashMap::new(),
            })
        }
    }

    impl AiAgent for AcmeAgent {
        fn id(&self) -> &AgentId {
            &self.id
        }
        fn display_name(&self) -> &str {
            "Acme Agent"
        }
        fn legacy_tool_kind(&self) -> Option<ToolKind> {
            None
        }
        fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
            AgentCapabilities {
                structured: true,
                terminal: false,
                quota: self.quota_enabled,
                mcp: true,
                auth_mode: AgentAuthMode::Accounts,
                session_usage_mode: SessionUsageMode::Tokens,
                ..Default::default()
            }
        }
        fn permission_modes(&self, mode: SessionMode) -> &'static [&'static str] {
            match mode {
                SessionMode::Structured => self.structured_modes,
                SessionMode::Terminal => &[],
            }
        }
        fn resolve_program(&self, _settings: &DaemonSettings) -> Result<PathBuf> {
            Ok(PathBuf::from("acme-agent"))
        }
        fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
            AgentInfo {
                id: self.id.clone(),
                display_name: self.display_name().into(),
                available: true,
                enabled: true,
                custom: false,
                path: Some("/usr/local/bin/acme-agent".into()),
                version: Some("1.0.0".into()),
                oauth_isolation: AccountIsolation::Isolated,
                account_count: 0,
                active_account_id: None,
                active_account_label: None,
                color: None,
                login_hint: None,
                capabilities: self.capabilities(settings),
            }
        }
        fn inject_mcp(&self, _servers: &[McpServerConfig], _extra_args: &mut Vec<String>) -> Vec<Value> {
            vec![]
        }
        fn start_structured(
            &self,
            _spec: StartSpec,
            _em: Emitter,
            _rx: mpsc::UnboundedReceiver<AdapterCmd>,
        ) {
        }
        fn model_policy(&self) -> &dyn AgentModelPolicy {
            &self.policy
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
        fn history(&self) -> Option<&dyn AgentHistory> {
            Some(self)
        }
        fn native_memory_sources(
            &self,
            project_root: Option<&Path>,
            _home: &Path,
        ) -> Vec<NativeMemorySource> {
            let mut out = Vec::new();
            if let Some(root) = project_root {
                out.push(NativeMemorySource {
                    source: "acme-agent",
                    path: root.join("ACME.md"),
                    scope: yi_proto::MemoryScope::Project,
                    id_hint: Some("acme-agent-rules"),
                    is_dir: false,
                });
            }
            out
        }
    }

    impl AgentHistory for AcmeAgent {
        fn session_exists(&self, _external_id: &str, _data_dir: Option<&Path>) -> bool {
            false
        }
        fn read_offline(&self, external_id: &str, _data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
            Err(crate::history::session_not_found(self.display_name(), external_id))
        }
        fn session_file(&self, _external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
            None
        }
        fn list_history<'a>(
            &'a self,
            _ctx: &'a crate::history::HistoryListContext<'a>,
        ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
            let id = self.id.clone();
            Box::pin(async move {
                if id.as_str() != "acme-agent" {
                    return crate::history::HistoryListContribution::default();
                }
                crate::history::HistoryListContribution {
                    entries: vec![(
                        HistoryEntry {
                            agent: Some(id),
                            tool: ToolKind::Acp,
                            id: "acme-hist-1".into(),
                            cwd: "/projects/acme-demo".into(),
                            title: "Acme synthetic history".into(),
                            updated_at: 1_800_000_000_000,
                            project_root: None,
                            branch: None,
                            message_count: Some(3),
                            file_size: None,
                            readable: false,
                            imported_session_id: None,
                            noise: false,
                        },
                        None,
                    )],
                    from_cache: false,
                    syncing: false,
                }
            })
        }
    }

    #[tokio::test]
    async fn synthetic_tenth_builtin_agent_supports_accounts_quota_and_stats_without_tool_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("yi-base");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let acme_id = AgentId::builtin("acme-agent");
        assert!(
            acme_id.to_tool_kind().is_none(),
            "synthetic agent must not exist in closed ToolKind enum"
        );

        let registry = Arc::new(
            AgentRegistry::new(false)
                .with_extra_builtin(Arc::new(AcmeAgent::new()))
                .with_extra_builtin(Arc::new(AcmeAgent::with_id("acme-no-quota", false)))
                .with_extra_builtin(Arc::new(AcmeAgent::terminal_only("acme-term-only"))),
        );
        let accounts = Arc::new(AccountManager::with_dirs(registry.clone(), base.clone(), home.clone()));
        let store = Store::open_memory().unwrap();
        let hub = Hub::with_accounts(store, DaemonSettings::default(), accounts.clone());

        // 1. AccountManager lifecycle (save, list, resolve, activate, export/import) with open AgentId
        let a1 = accounts
            .save(SaveAccountRequest {
                label: Some("Acme Primary".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "acme-secret-1".into(),
                    ..Default::default()
                }),
                activate: true,
                ..SaveAccountRequest::for_agent(acme_id.clone())
            })
            .unwrap();
        let a2 = accounts
            .save(SaveAccountRequest {
                label: Some("Acme Backup".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "acme-secret-2".into(),
                    ..Default::default()
                }),
                activate: false,
                ..SaveAccountRequest::for_agent(acme_id.clone())
            })
            .unwrap();
        assert_eq!(a1.agent.as_ref(), Some(&acme_id));

        let resolved = accounts.resolve(&acme_id, None).expect("active account");
        assert_eq!(resolved.id, a1.id);
        assert_eq!(
            resolved.env.get("ACME_API_KEY").map(String::as_str),
            Some("acme-secret-1")
        );

        let act = accounts.activate(&acme_id, &a2.id).unwrap();
        assert_eq!(act.account.id, a2.id);
        assert_eq!(accounts.active_account_id(&acme_id).as_deref(), Some(a2.id.as_str()));

        // Export -> import into an isolated fresh AccountManager
        let bundle = accounts.export_bundle(&acme_id, &a1.id).unwrap();
        let base2 = tmp.path().join("yi-base-2");
        std::fs::create_dir_all(&base2).unwrap();
        let accounts2 = AccountManager::with_dirs(registry.clone(), base2, home.clone());
        let imported = accounts2.import_bundle(bundle).unwrap();
        assert_eq!(imported.agent.as_ref(), Some(&acme_id));
        assert_eq!(imported.label, "Acme Primary");

        // 2. Unified detection includes acme-agent with live account count
        let detected = registry.detect(&DaemonSettings::default(), &accounts, true);
        let acme_info = detected
            .iter()
            .find(|a| a.id == acme_id)
            .expect("acme-agent in detect()");
        assert_eq!(acme_info.account_count, 2);
        assert!(acme_info.capabilities.quota);
        assert_eq!(acme_info.capabilities.auth_mode, AgentAuthMode::Accounts);

        // 3. Quota probe & cache persistence under `<base>/accounts/acme-agent/<id>/quota.json`
        let quotas = crate::probe::quotas_for_registry(&hub, Some(&acme_id), true, false)
            .await
            .unwrap();
        let groups = quotas["agents"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["agent"], "acme-agent");
        assert_eq!(groups[0]["tool"], "acme-agent");
        let acc_entries = groups[0]["accounts"].as_array().unwrap();
        assert_eq!(acc_entries.len(), 2);
        let q0 = &acc_entries[0]["quota"];
        assert_eq!(q0["agent"], "acme-agent");
        assert_eq!(q0["account"]["plan"], "Acme Pro");
        assert_eq!(q0["windows"][0]["usedPercent"], 25.0);
        let quota_file = base
            .join("accounts")
            .join("acme-agent")
            .join(&a1.id)
            .join("quota.json");
        assert!(quota_file.is_file(), "quota.json should persist at {}", quota_file.display());
        let cached = crate::probe::cached_quota(&acme_id, &a1.id, &base).expect("cached quota");
        assert_eq!(cached["windows"][0]["detail"], "250 / 1000");

        // 3b. An account-capable built-in agent with `capabilities.quota = false` must NEVER be probed
        //     by `quotas_for_registry` (neither explicitly filtered nor in registry-wide collection).
        let no_quota_id = AgentId::builtin("acme-no-quota");
        let _nq_acc = accounts
            .save(SaveAccountRequest {
                label: Some("NoQuota Key".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "nq-key-1".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(no_quota_id.clone())
            })
            .unwrap();
        let nq_quotas = crate::probe::quotas_for_registry(&hub, Some(&no_quota_id), true, true)
            .await
            .unwrap();
        assert!(
            nq_quotas["agents"].as_array().unwrap().is_empty(),
            "agent with capabilities.quota == false must be excluded from quotas_for_registry"
        );

        // 4. Token usage stats aggregation includes acme-agent via AgentStatsSource
        let usage = crate::stats::usage_with_registry(&hub.store, &registry, &UsageQuery::default())
            .unwrap();
        assert_eq!(usage["totals"]["acme-agent"]["inputTokens"], 1200);
        assert_eq!(usage["totals"]["acme-agent"]["outputTokens"], 300);
        assert_eq!(usage["models"]["acme-agent"]["acme-1"], 1550.0);
        assert!(usage["fromLogs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "acme-agent"));

        // 5. History listing includes acme-agent via AgentHistory::list_history without ToolKind
        let hist_filtered = crate::history::list_query_with_registry(
            crate::history::HistoryListOpts {
                agent: Some(acme_id.clone()),
                local_only: true,
                ..Default::default()
            },
            Some(&hub.store),
            &registry,
            &DaemonSettings::default(),
            Some(&accounts),
            &std::collections::HashMap::new(),
        )
        .await;
        assert_eq!(hist_filtered.entries.len(), 1);
        assert_eq!(hist_filtered.entries[0].id, "acme-hist-1");
        assert_eq!(hist_filtered.entries[0].agent.as_ref(), Some(&acme_id));
        assert_eq!(hist_filtered.entries[0].title, "Acme synthetic history");
        assert!(usage["daily"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["agent"] == "acme-agent" && row["tool"] == "acme-agent"));

        // 6. Account listing returns the cached quota for acme-agent
        let listed = accounts.list(
            Some(&acme_id),
            &HashMap::new(),
            &|agent, aid| crate::probe::cached_quota(agent, aid, &base),
            false,
        );
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].agent.as_ref(), Some(&acme_id));
        assert!(listed[0].accounts.iter().all(|a| a.quota.is_some()));

        // 7. Permission inheritance, child validation, and session.create validation work for acme-agent
        assert_eq!(
            hub.inherit_permission_mode_for(&acme_id, SessionMode::Structured, Some("bypass")),
            "bypass"
        );
        assert_eq!(
            hub.inherit_permission_mode_for(&acme_id, SessionMode::Structured, Some("auto")),
            "default"
        );
        assert_eq!(
            crate::console_mcp::domains::session::validate_child_permission_mode(
                &hub,
                "bypass",
                Some(&acme_id),
                Some("bypass"),
            )
            .unwrap(),
            Some("bypass".into())
        );
        assert!(
            crate::console_mcp::domains::session::validate_child_permission_mode(
                &hub,
                "bypass",
                Some(&acme_id),
                Some("auto"),
            )
            .is_err(),
            "acme-agent only supports default/bypass and must reject auto"
        );
        // Known terminal-only agent (empty structured permission_modes) must reject structured modes
        let term_only_id = AgentId::builtin("acme-term-only");
        assert!(
            crate::console_mcp::domains::session::validate_child_permission_mode(
                &hub,
                "bypass",
                Some(&term_only_id),
                Some("default"),
            )
            .is_err(),
            "known terminal-only agent must reject structured permissionMode"
        );
        // Unregistered agent passes permission check so downstream emits unknownTool/agentNotFound
        let unknown_id = AgentId::builtin("unregistered-agent");
        assert_eq!(
            crate::console_mcp::domains::session::validate_child_permission_mode(
                &hub,
                "bypass",
                Some(&unknown_id),
                Some("default"),
            )
            .unwrap(),
            Some("default".into())
        );

        // 8. Code review reviewer auto-pick and explicit targeting support acme-agent
        let picked_review = crate::review_service::pick_reviewer_agent_from(
            &detected,
            None,
            Some(&crate::review_service::ReviewTarget::Agent(acme_id.clone())),
            None,
        )
        .unwrap();
        assert_eq!(picked_review.id, acme_id);

        // 9. Native memory import discovers acme-agent rules via AiAgent::native_memory_sources
        let project_dir = tmp.path().join("acme-proj");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join("ACME.md"), "# Acme Rules\nAlways test OCP.\n").unwrap();
        let mem_store = crate::memory::store::MemoryStore::new(Some(tmp.path().join("memories")));
        let (candidates, _) =
            mem_store.scan_import_with_agents(Some(&project_dir), registry.builtins());
        assert!(
            candidates.iter().any(|c| c.source == "acme-agent" && c.suggested_id == "acme-agent-rules"),
            "expected acme-agent native memory candidate, got: {:?}",
            candidates.iter().map(|c| (&c.source, &c.suggested_id)).collect::<Vec<_>>()
        );

        // 10. McpServerConfig with open built-in agent (`tools: []`, `agents: ["acme-agent"]`) round-trips
        let mcp_cfg: McpServerConfig = serde_json::from_value(serde_json::json!({
            "name": "acme-mcp",
            "enabled": true,
            "transport": "stdio",
            "command": "echo",
            "agents": ["acme-agent"],
            "tools": []
        }))
        .unwrap();
        assert!(mcp_cfg.matches_agent(&acme_id));
        assert!(!mcp_cfg.matches_agent(&AgentId::try_new("claude").unwrap()));

        // 11. Bot config accepts open built-in agent IDs without hardcoded lists
        assert!(yi_bots::config::is_valid_bot_agent("acme-agent"));

        crate::probe::clear_account_cache(&acme_id, &a1.id);
        crate::probe::clear_account_cache(&acme_id, &a2.id);
    }

    #[test]
    fn core_subsystems_contain_zero_concrete_agent_names() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let cases: &[(&str, usize, &[&str], &[&str])] = &[
            ("adapters/acp/dialect.rs", 350, &["ToolKind::", "agent_ids::"], &[]),
            ("tools.rs", 150, &["ToolKind::", "agent_ids::"], &[]),
            (
                "history.rs",
                700,
                &["ToolKind::", "agent_ids::"],
                &["\"cursor\":", "\"nextCursor\""],
            ),
            ("skills.rs", 350, &["ToolKind::", "agent_ids::"], &[]),
            ("mcp.rs", 800, &["agent_ids::"], &[]),
            (
                "agents/common/jsonl_rewind.rs",
                120,
                &["ToolKind", "agent_ids::"],
                &[],
            ),
            (
                "agents/common/projects_jsonl.rs",
                250,
                &["ToolKind", "agent_ids::"],
                &[],
            ),
            (
                "memory/store.rs",
                1500,
                &["ToolKind::", "agent_ids::", "encode_claude_project_dir"],
                &["\"&amp;\""],
            ),
            (
                "review_service.rs",
                1200,
                &["ToolKind::", "agent_ids::"],
                &["\"&amp;\""],
            ),
        ];
        for &(rel, min_lines, extra_forbidden, allowed_markers) in cases {
            let full = std::fs::read_to_string(src_dir.join(rel))
                .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
            let normalized = full.replace("\r\n", "\n");
            let prod = normalized
                .split_once("\n#[cfg(test)]")
                .map(|(p, _)| p)
                .unwrap_or(normalized.as_str());
            assert!(
                prod.lines().count() >= min_lines,
                "{rel} guard must cover full production code (got {} lines, expected >= {min_lines})",
                prod.lines().count()
            );
            super::arch_guards::assert_zero_concrete_agents(
                rel,
                prod,
                extra_forbidden,
                allowed_markers,
            );
        }
    }

    #[test]
    fn detect_refresh_bumps_generation_preventing_stale_cold_probe_overwrite() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc as std_mpsc;

        struct StagedDetectAgent {
            inner: AcmeAgent,
            calls: AtomicUsize,
            first_started_tx: Mutex<Option<std_mpsc::Sender<()>>>,
            release_first_rx: Mutex<Option<std_mpsc::Receiver<()>>>,
        }

        impl AiAgent for StagedDetectAgent {
            fn id(&self) -> &AgentId {
                self.inner.id()
            }
            fn display_name(&self) -> &str {
                self.inner.display_name()
            }
            fn legacy_tool_kind(&self) -> Option<ToolKind> {
                self.inner.legacy_tool_kind()
            }
            fn capabilities(&self, settings: &DaemonSettings) -> AgentCapabilities {
                self.inner.capabilities(settings)
            }
            fn permission_modes(&self, mode: SessionMode) -> &'static [&'static str] {
                self.inner.permission_modes(mode)
            }
            fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf> {
                self.inner.resolve_program(settings)
            }
            fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let mut info = self.inner.detect_info(settings);
                if n == 0 {
                    if let Some(tx) = self.first_started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release_first_rx.lock().unwrap().take() {
                        let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                    }
                    info.version = Some("1.0.0-stale".into());
                } else {
                    info.version = Some("2.0.0-fresh".into());
                }
                info
            }
            fn inject_mcp(&self, servers: &[McpServerConfig], extra_args: &mut Vec<String>) -> Vec<Value> {
                self.inner.inject_mcp(servers, extra_args)
            }
            fn start_structured(
                &self,
                spec: StartSpec,
                em: Emitter,
                rx: mpsc::UnboundedReceiver<AdapterCmd>,
            ) {
                self.inner.start_structured(spec, em, rx);
            }
            fn model_policy(&self) -> &dyn AgentModelPolicy {
                self.inner.model_policy()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let (started_tx, started_rx) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel();
        let agent: Arc<dyn AiAgent> = Arc::new(StagedDetectAgent {
            inner: AcmeAgent::new(),
            calls: AtomicUsize::new(0),
            first_started_tx: Mutex::new(Some(started_tx)),
            release_first_rx: Mutex::new(Some(release_rx)),
        });
        let mut builtins_by_id = HashMap::new();
        builtins_by_id.insert(agent.id().as_str().to_string(), agent.clone());
        let registry = Arc::new(AgentRegistry {
            builtins_ordered: vec![agent],
            builtins_by_id,
            detect_cache: Mutex::new(DetectCache::default()),
        });
        let accounts = Arc::new(AccountManager::with_dirs(
            registry.clone(),
            tmp.path().join("base"),
            tmp.path().join("home"),
        ));
        let settings = DaemonSettings::default();

        // Start slow cold `detect(refresh=false)` in background.
        let reg1 = registry.clone();
        let acc1 = accounts.clone();
        let set1 = settings.clone();
        let slow_handle = std::thread::spawn(move || reg1.detect(&set1, &acc1, false));
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("cold detect should start");

        // Run `detect(refresh=true)` while cold detect is still blocked -> bumps generation & populates cache.
        let refreshed = registry.detect(&settings, &accounts, true);
        assert_eq!(refreshed[0].version.as_deref(), Some("2.0.0-fresh"));

        // Release the earlier cold detect; it returns its own result but MUST NOT overwrite the cache.
        let _ = release_tx.send(());
        let stale = slow_handle.join().unwrap();
        assert_eq!(stale[0].version.as_deref(), Some("1.0.0-stale"));

        // Subsequent cached read must still serve the refreshed version.
        let after = registry.detect(&settings, &accounts, false);
        assert_eq!(after[0].version.as_deref(), Some("2.0.0-fresh"));
    }
}

#[cfg(test)]
pub(crate) mod arch_guards {
    pub(crate) const BUILTIN_AGENT_NAMES: &[&str] = &[
        "claude",
        "codex",
        "cursor",
        "kiro",
        "qoder",
        "codebuddy",
        "antigravity",
        "opencode",
        "pi",
        "copilot",
        "kimi",
        "trae",
        "goose",
        "amp",
        "devin",
        "grok",
    ];

    /// Split code text into lowercase alphanumeric word tokens (handling both `snake_case` and
    /// `camelCase`/`PascalCase` boundaries) so short slugs like `"pi"` match standalone words
    /// (`isPiSession`, `KiroDialect`, `CodebuddyState`) without false positives on `api`,
    /// `ApiKey`, `pick`, `pipe`, or `topic`.
    pub(crate) fn identifier_words(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for chunk in text.split(|c: char| !c.is_ascii_alphanumeric()) {
            if chunk.is_empty() {
                continue;
            }
            out.push(chunk.to_ascii_lowercase());
            let bytes = chunk.as_bytes();
            let mut start = 0;
            for i in 1..bytes.len() {
                let prev = bytes[i - 1];
                let cur = bytes[i];
                let next_lower = i + 1 < bytes.len() && bytes[i + 1].is_ascii_lowercase();
                let boundary = (cur.is_ascii_uppercase() && prev.is_ascii_lowercase())
                    || (cur.is_ascii_uppercase() && prev.is_ascii_uppercase() && next_lower)
                    || (cur.is_ascii_digit() != prev.is_ascii_digit());
                if boundary {
                    out.push(chunk[start..i].to_ascii_lowercase());
                    start = i;
                }
            }
            if start > 0 && start < bytes.len() {
                out.push(chunk[start..].to_ascii_lowercase());
            }
        }
        out
    }

    #[test]
    fn identifier_words_catches_camel_case_without_false_positives() {
        for bad in [
            "KiroDialect",
            "CodebuddyState",
            "isPiSession",
            "useClaudeMode",
            "ACPClaude",
            "PIAdapter",
            "Claude2Dialect",
            "getPi2",
        ] {
            let words = identifier_words(bad);
            assert!(
                words.iter().any(|w| BUILTIN_AGENT_NAMES.contains(&w.as_str())),
                "expected `{bad}` to trigger concrete-agent word check, got {words:?}"
            );
        }
        for safe in ["ApiKey", "HTTPAPI", "APIv2", "pickOne", "pipeLine", "topicName", "spinLock"] {
            let words = identifier_words(safe);
            assert!(
                !words.iter().any(|w| BUILTIN_AGENT_NAMES.contains(&w.as_str())),
                "expected `{safe}` not to false-match, got {words:?}"
            );
        }
    }

    /// Assert that `prod_source` (excluding `#[cfg(test)]` sections) contains none of the 9
    /// built-in concrete agent names as standalone word tokens (ignoring `//` comments) and none
    /// of `extra_forbidden`. Lines containing any marker in `allowed_line_markers` are skipped
    /// (for genuine non-agent homonyms like JSON-RPC `"cursor":` pagination or VT100 `on_cursor_query`).
    pub(crate) fn assert_zero_concrete_agents(
        label: &str,
        prod_source: &str,
        extra_forbidden: &[&str],
        allowed_line_markers: &[&str],
    ) {
        for (idx, line) in prod_source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("").trim();
            if code.is_empty() {
                continue;
            }
            if allowed_line_markers.iter().any(|m| code.contains(m)) {
                continue;
            }
            for pat in extra_forbidden {
                assert!(
                    !code.contains(pat),
                    "Architecture violation in {label}:{}: found `{pat}` in `{code}`",
                    idx + 1
                );
            }
            for word in identifier_words(code) {
                if BUILTIN_AGENT_NAMES.contains(&word.as_str()) {
                    panic!(
                        "Architecture violation in {label}:{}: found concrete agent word `{word}` in `{code}`",
                        idx + 1
                    );
                }
            }
        }
    }
}
