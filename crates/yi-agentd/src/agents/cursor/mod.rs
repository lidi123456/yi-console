//! Cursor (`cursor-agent`) AI Agent implementation.

pub(crate) mod accounts;
pub(crate) mod history;
pub(crate) mod probe;

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard,
    LoginCommandSpec, SaveAccountRequest, SnapshotBundle, StoredAccount,
};
use crate::adapters::{AdapterCmd, StartSpec};
use crate::agents::common::{inject_acp_mcp, perm_spec, update_cap};
use crate::agents::{
    AgentAccountDriver, AgentHistory, AgentModelPolicy, AgentProbe, AgentSkills, AgentTerminal,
    AiAgent, BoxFuture, LaunchContext, SlashDecision, TerminalTrackingStrategy,
};
use crate::hub::{error_detail_of, Emitter, Hub, SessionRt};
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::mpsc;
use yi_proto::*;

pub(crate) const ID: &str = "cursor";
pub(crate) const BINARY_NAMES: &[&str] = &["cursor-agent", "agent"];
const PERMS_STRUCTURED: &[&str] = &["default", "acceptEdits", "plan", "bypass"];
const PERMS_TERMINAL: &[&str] = &["default", "plan", "bypass"];
const REPO_SKILL_DIRS: &[&str] = &[".cursor/skills", ".claude/skills", ".agents/skills"];
const AGENT_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const AGENT_VERSION_NEGATIVE_TTL: Duration = Duration::from_secs(20);

#[derive(Hash, PartialEq, Eq)]
struct AgentVersionCacheKey {
    path: PathBuf,
    mtime_nanos: u128,
    len: u64,
}

#[derive(Clone)]
struct CachedAgentVersion {
    version: Option<String>,
    cached_at: Instant,
}

impl CachedAgentVersion {
    fn is_fresh(&self, now: Instant) -> bool {
        self.version.is_some()
            || now.saturating_duration_since(self.cached_at) < AGENT_VERSION_NEGATIVE_TTL
    }
}

static AGENT_VERSION_CACHE: OnceLock<Mutex<HashMap<AgentVersionCacheKey, CachedAgentVersion>>> =
    OnceLock::new();

pub(crate) fn clear_agent_version_cache() {
    if let Some(cache) = AGENT_VERSION_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.clear();
        }
    }
}

fn path_looks_like_grok(path: &Path) -> bool {
    let has_grok_marker = |p: &Path| {
        let mut saw_xai_scope = false;
        for c in p.components() {
            let Some(s) = c.as_os_str().to_str() else {
                continue;
            };
            if s.eq_ignore_ascii_case(".grok") || s.eq_ignore_ascii_case("@xai-official") {
                return true;
            }
            if saw_xai_scope && s.eq_ignore_ascii_case("grok") {
                return true;
            }
            saw_xai_scope = s.eq_ignore_ascii_case("@xai-official");
        }
        p.file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| {
                let low = stem.to_ascii_lowercase();
                low == "grok" || low.starts_with("grok-")
            })
    };
    if has_grok_marker(path) {
        return true;
    }
    if std::fs::canonicalize(path)
        .ok()
        .is_some_and(|canon| has_grok_marker(&canon))
    {
        return true;
    }
    // Inspect small npm/pnpm/yarn `.cmd`/`.bat` shims without spawning a subprocess.
    let is_batch_shim = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if is_batch_shim {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.len() <= 8192 {
                if let Ok(body) = std::fs::read_to_string(path) {
                    let low = body.to_ascii_lowercase();
                    if low.contains("@xai-official/grok")
                        || low.contains("@xai-official\\grok")
                        || low.contains("grok-windows")
                        || low.contains("grok-linux")
                        || low.contains("grok-darwin")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn has_windows_runnable_extension(path: &Path) -> bool {
    // Match `adapters::std_command` on Windows (`.cmd`/`.bat` via `cmd /c`, `.exe`/`.com` direct);
    // `.ps1` cannot be launched directly via `CreateProcessW` and must never pass as a runnable shim.
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "exe" | "com" | "cmd" | "bat"))
}

fn cache_key_for(path: &Path) -> Option<AgentVersionCacheKey> {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&canon).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(AgentVersionCacheKey {
        path: canon,
        mtime_nanos,
        len: meta.len(),
    })
}

fn probe_agent_version_cached(path: &Path) -> Option<String> {
    let key = cache_key_for(path);
    let cache = AGENT_VERSION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let now = Instant::now();
    if let Some(ref k) = key {
        if let Ok(guard) = cache.lock() {
            if let Some(hit) = guard.get(k) {
                if hit.is_fresh(now) {
                    return hit.version.clone();
                }
            }
        }
    }
    let probed = crate::tools::version_of_timeout(path, AGENT_VERSION_PROBE_TIMEOUT);
    if let Some(k) = key {
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 128 {
                guard.clear();
            }
            guard.insert(
                k,
                CachedAgentVersion {
                    version: probed.clone(),
                    cached_at: Instant::now(),
                },
            );
        }
    }
    probed
}

/// Classify an `agent` PATH candidate. Returns `Some(version_opt)` when it can be Cursor,
/// or `None` when it belongs to Grok or is an unexecutable Windows shim.
fn inspect_agent_candidate(path: &Path) -> Option<Option<String>> {
    if path_looks_like_grok(path) {
        return None;
    }
    let ver = probe_agent_version_cached(path);
    if ver.as_deref().is_some_and(|v| {
        let low = v.trim_start().to_ascii_lowercase();
        low.starts_with("grok ") || low == "grok"
    }) {
        return None;
    }
    // Defense-in-depth on Windows: reject extensionless POSIX shims or non-runnable files
    // that failed `--version` so they cannot shadow a genuine Cursor binary later on PATH.
    if cfg!(windows) && ver.is_none() && !has_windows_runnable_extension(path) {
        return None;
    }
    Some(ver)
}

/// Resolve Cursor CLI and optionally reuse any `--version` output already probed while
/// filtering foreign `agent` aliases (so `detect_info` never spawns `agent --version` twice).
fn resolve_cursor_binary_with_version(
    settings: &DaemonSettings,
) -> Option<(PathBuf, Option<Option<String>>)> {
    if let Some(o) = settings.effective_agent_override(ID) {
        if !o.command.is_empty() {
            let p = crate::tools::which(&o.command).or_else(|| Some(PathBuf::from(&o.command)))?;
            return Some((p, None));
        }
    }
    if let Some(p) = crate::tools::which("cursor-agent") {
        return Some((p, None));
    }
    for cand in crate::tools::which_all("agent") {
        if let Some(probed_ver) = inspect_agent_candidate(&cand) {
            return Some((cand, Some(probed_ver)));
        }
    }
    None
}

/// Resolve Cursor CLI without accidentally picking up Grok Build's `agent` alias symlink or shim.
pub(crate) fn resolve_cursor_binary(settings: &DaemonSettings) -> Option<PathBuf> {
    resolve_cursor_binary_with_version(settings).map(|(p, _)| p)
}

/// Async wrapper around `resolve_cursor_binary` so cold `--version` probes never block Tokio workers.
pub(crate) async fn resolve_cursor_binary_async(settings: &DaemonSettings) -> Option<PathBuf> {
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || resolve_cursor_binary(&settings))
        .await
        .ok()
        .flatten()
}

pub(crate) fn cursor_skill_scope(desc: &str) -> Option<&'static str> {
    let trimmed = desc.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("(project skill)") {
        Some("repo")
    } else if lower.ends_with("(user skill)") || lower.ends_with("(global skill)") {
        Some("user")
    } else if lower.ends_with("(builtin skill)") {
        Some("system")
    } else {
        None
    }
}

pub struct CursorAgent {
    id: AgentId,
    model_policy: CursorModelPolicy,
}

impl CursorAgent {
    pub fn new() -> Self {
        Self {
            id: AgentId::builtin(ID),
            model_policy: CursorModelPolicy {
                agent_id: AgentId::builtin(ID),
                config_checked: Mutex::new(HashSet::new()),
            },
        }
    }
}

fn auth_schema() -> AgentAuthSchema {
    AgentAuthSchema {
        oauth_label_key: "authOauth".into(),
        api_key_label_key: "authCursorApiKey".into(),
        isolation_chip_key: None,
        login_flows: vec![AgentLoginFlowSpec {
            id: "oauth".into(),
            mode: None,
            dialog_kind: LoginDialogKind::Link,
            title_key: "optLoginCursor".into(),
            subtitle_key: Some("optLoginCursorSub".into()),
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
                env: None,
                label: Some("CURSOR_API_KEY".into()),
                title_key: None,
                placeholder: Some("crsr_… / key_…".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("CURSOR_API_ENDPOINT".into()),
                label: None,
                title_key: Some("fieldEndpoint".into()),
                placeholder: Some("https://api2.cursor.sh".into()),
                advanced: true,
            }),
            model: None,
            auth_token: Some(ApiKeyFieldSpec {
                env: Some("CURSOR_AUTH_TOKEN".into()),
                label: None,
                title_key: None,
                placeholder: None,
                advanced: true,
            }),
            supports_provider: false,
            key_only: false,
            hint_key: Some("cursorKeyHint".into()),
            name_title_key: Some("fieldNameCursor".into()),
            add_title_key: None,
            add_subtitle_key: Some("optApiKeyCursorSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

struct CursorModelPolicy {
    agent_id: AgentId,
    /// Models whose cached empty parameter list was re-confirmed by Cursor since daemon startup.
    config_checked: Mutex<HashSet<String>>,
}

impl AgentModelPolicy for CursorModelPolicy {
    fn scope_agent_id(&self) -> Option<&AgentId> {
        Some(&self.agent_id)
    }

    fn supports_model_config(&self) -> bool {
        true
    }

    fn normalize_model_id<'a>(&self, model: &'a str) -> &'a str {
        crate::hub::models::base_model(model)
    }

    fn is_truncated_list(&self, models: &[ModelOption], saved: &[ModelOption]) -> bool {
        models.len() <= 4 && models.len() * 2 < saved.len()
    }

    fn retry_on_incomplete_probe(&self) -> bool {
        true
    }

    fn on_session_models_open(
        &self,
        hub: &Arc<Hub>,
        rt: &Arc<SessionRt>,
        info: &SessionInfo,
        _models: &[ModelOption],
    ) {
        if info.mode == SessionMode::Structured
            && info.model_config_options.is_empty()
            && !info.model_config_pending
            && hub.running_tx(rt).is_none()
        {
            if let Some(model) = info
                .model
                .as_deref()
                .filter(|m| !m.is_empty())
                .filter(|m| hub.cached_config_for(&info.agent_id().unwrap_or_else(|| AgentId::builtin(ID)), m).is_none())
            {
                let base = self.normalize_model_id(model).to_string();
                hub.set_info_any(rt, |i| {
                    i.model_config_pending = true;
                    true
                });
                hub.discover_model_config(&AgentId::builtin(ID), &base, &info.cwd, info.account_id.clone());
            }
        }
    }

    fn is_empty_config_confirmed(&self, model: &str) -> bool {
        self.config_checked.lock().unwrap().contains(model)
    }

    fn mark_config_confirmed(&self, model: &str) {
        self.config_checked.lock().unwrap().insert(model.to_string());
    }

    #[cfg(test)]
    fn reset_test_state(&self) {
        self.config_checked.lock().unwrap().clear();
    }
}

impl AgentHistory for CursorAgent {
    fn offline_readable(&self) -> bool {
        false
    }
    fn list_history<'a>(
        &'a self,
        ctx: &'a crate::history::HistoryListContext<'a>,
    ) -> BoxFuture<'a, crate::history::HistoryListContribution> {
        Box::pin(async move {
            let mut local_entries = tokio::task::spawn_blocking(history::list_cursor_local)
                .await
                .unwrap_or_default();
            let mut from_cache = false;
            let mut syncing = false;
            let cursor_id = AgentId::builtin(ID);
            let resolved = ctx.accounts.and_then(|a| a.resolve(&cursor_id, None));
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
            if let Some((_, acp_entries)) = cached_acp {
                history::merge_cursor_acp_metadata(&mut local_entries, &acp_entries);
                from_cache = true;
            }
            if !ctx.opts.local_only {
                if let Some(p) = resolve_cursor_binary_async(ctx.settings).await {
                    if ctx.opts.refresh || !ctx.opts.cached_first {
                        if let (Some(mgr), Some(res)) = (ctx.accounts, &resolved) {
                            if res.auth_kind == AccountAuthKind::Oauth {
                                let _ = accounts::ensure_cursor_oauth_host_clean(mgr, &res.id);
                            }
                        }
                        let env = resolved.as_ref().map(|r| r.env.clone()).unwrap_or_default();
                        let unset = resolved.as_ref().map(|r| r.env_unset.clone()).unwrap_or_default();
                        let probe_args = crate::adapters::acp::AcpDialect::probe_args(
                            &crate::adapters::acp::CursorDialect::new(),
                        );
                        if let Ok(acp_entries) = crate::history::list_acp_singleflight(
                            &self.id,
                            &account_key,
                            &p,
                            &probe_args,
                            &env,
                            &unset,
                            None,
                            ctx.store,
                        )
                        .await
                        {
                            history::merge_cursor_acp_metadata(&mut local_entries, &acp_entries);
                        }
                    } else if !cache_fresh {
                        syncing = true;
                    }
                }
            }
            crate::history::HistoryListContribution {
                entries: local_entries.into_iter().map(|e| (e, None)).collect(),
                from_cache,
                syncing,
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
    fn session_file(&self, _external_id: &str, _data_dir: Option<&Path>) -> Option<PathBuf> {
        None
    }
    fn on_mode_switch(&self, external_id: &str, cwd: &str, to_terminal: bool) -> Result<()> {
        history::cursor_handoff(external_id, cwd, to_terminal)
    }
}

impl AgentSkills for CursorAgent {
    fn repo_skill_dirs(&self) -> &'static [&'static str] {
        REPO_SKILL_DIRS
    }

    fn user_skill_dirs(&self, _config_dir: Option<&Path>, host_home: &Path) -> Vec<PathBuf> {
        vec![
            host_home.join(".cursor").join("skills"),
            host_home.join(".claude").join("skills"),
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
        for cmd in cmds.iter_mut() {
            if cmd.kind.is_none() {
                if let Some(sc) = cursor_skill_scope(&cmd.description) {
                    cmd.kind = Some("skill".into());
                    cmd.scope = Some(sc.into());
                }
            }
        }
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

impl AgentTerminal for CursorAgent {
    fn interactive_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![];
        if let Some(r) = &spec.resume {
            a.extend(["--resume".into(), r.clone()]);
        }
        // Do not pass --model: ACP model ids carry parameters that fail in Cursor's interactive TUI.
        if spec.permission_mode == "bypass" {
            a.push("--force".into());
        }
        if spec.permission_mode == "plan" {
            a.push("--plan".into());
        }
        a
    }

    fn tracking_strategy(&self) -> TerminalTrackingStrategy {
        TerminalTrackingStrategy::NewestInDir
    }
}

impl AgentProbe for CursorAgent {
    fn probe_models<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        settings: &'a DaemonSettings,
        account_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::probe::ModelsProbe>> {
        Box::pin(crate::probe::models_detailed_for_agent(hub, self, settings, account_id))
    }

    fn prepare_probe_env(
        &self,
        hub: &Arc<Hub>,
        penv: &mut crate::probe::ProbeEnv,
        for_quota: bool,
    ) -> Result<()> {
        if penv.auth_kind != Some(AccountAuthKind::Oauth) {
            return Ok(());
        }
        let Some(aid) = penv.account_id.clone() else {
            return Ok(());
        };
        if for_quota {
            if !accounts::has_clean_cursor_oauth_snapshot(&hub.accounts, &aid) {
                bail!(AppError::unauthorized(
                    "account.cursorCredentialsAreApiKey",
                    "Saved credentials for this Cursor OAuth account are an API key instead of a web OAuth login; click Re-login in Account Manager to authorize",
                ));
            }
            penv.fallback_auth_bytes = accounts::load_cursor_oauth_auth_bytes(&hub.accounts, &aid);
            if hub.accounts.active_account_id(&self.id).as_deref() == Some(aid.as_str())
                && !hub.has_running_host_session(&self.id)
            {
                let _ = accounts::ensure_cursor_oauth_host_clean(&hub.accounts, &aid);
            }
        } else if !hub.has_running_host_session(&self.id) {
            accounts::ensure_cursor_oauth_host_clean(&hub.accounts, &aid)?;
        }
        Ok(())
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
            if let Some(api_key) = penv
                .env
                .get("CURSOR_API_KEY")
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let key = api_key.to_string();
                let endpoint = probe::cursor_api_endpoint(penv);
                let ident = penv.identity.clone();
                return Some(Box::pin(async move {
                    let q = probe::cursor_api_key_account(&key, &endpoint, &ident).await?;
                    Ok(crate::probe::Probe {
                        quota: Some(q),
                        ..Default::default()
                    })
                }));
            }
            let q = crate::probe::api_key_quota(self.id.as_str(), penv);
            return Some(Box::pin(async move {
                Ok(crate::probe::Probe {
                    quota: Some(q),
                    ..Default::default()
                })
            }));
        }
        Some(Box::pin(async move {
            let q = probe::cursor_account(settings, penv).await?;
            Ok(crate::probe::Probe {
                quota: Some(q),
                ..Default::default()
            })
        }))
    }

    fn probe_model_config<'a>(
        &'a self,
        hub: &'a Arc<Hub>,
        model: &'a str,
        cwd: &'a Path,
        account_id: Option<&'a str>,
    ) -> Option<BoxFuture<'a, Result<Vec<ModelConfigOption>>>> {
        let hub = hub.clone();
        let model = model.to_string();
        let cwd = cwd.to_path_buf();
        let account_id = account_id.map(str::to_string);
        Some(Box::pin(async move {
            let settings = hub.settings.read().unwrap().clone();
            probe::cursor_model_config(&hub, &settings, &model, &cwd, account_id.as_deref()).await
        }))
    }
}

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["cursor"],
    known_pairs: &[
        ("cursor-access-token", "cursor-user"),
        ("cursor-refresh-token", "cursor-user"),
        ("cursor-api-key", "cursor-user"),
        ("Cursor", "cursor-access-token"),
        ("cursor", "default"),
    ],
    scoped_services: &[],
};

impl AgentAccountDriver for CursorAgent {
    fn oauth_isolation(&self) -> AccountIsolation {
        AccountIsolation::HostActive
    }

    fn driver_capabilities(&self) -> AccountDriverCapabilities {
        accounts::driver_capabilities()
    }

    fn keyring_spec(&self) -> Option<&'static crate::keyring::KeyringSpec> {
        (!accounts::cursor_file_store()).then_some(&KEYRING_SPEC)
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

    fn staging_auth_paths(&self, staging_home: &Path) -> Vec<(String, PathBuf)> {
        accounts::staging_auth_paths(staging_home)
    }

    fn after_host_snapshot_restored(&self, home_dir: &Path, snap: &SnapshotBundle) {
        accounts::sanitize_cursor_cli_config(home_dir, snap);
    }

    fn validate_host_snapshot_for_activate(&self, snap: &SnapshotBundle) -> Result<()> {
        accounts::validate_host_snapshot_for_activate(snap)
    }

    fn is_host_snapshot_saveable(&self, snap: &SnapshotBundle) -> bool {
        !accounts::cursor_snapshot_is_api_key(snap)
    }

    fn parse_host_identity(&self, mgr: &AccountManager, snap: &SnapshotBundle) -> AccountIdentity {
        accounts::parse_host_identity(mgr, snap)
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
        active_id: Option<&str>,
    ) -> ToolNativeStatus {
        accounts::probe_native_status(mgr, self, stored, active_id)
    }

    fn capture_host(
        &self,
        mgr: &AccountManager,
        host: &HostLockGuard<'_>,
        agent: &AgentId,
        _new_id: &str,
        source: Option<&str>,
    ) -> Result<CapturedAccount> {
        accounts::capture_host(mgr, host, agent, self, source)
    }

    fn default_api_key_label(&self) -> Option<&'static str> {
        Some("Cursor API Key")
    }

    fn login_command(&self, _mode: &str, _staging_dir: Option<&Path>) -> LoginCommandSpec {
        accounts::login_command()
    }

    fn validate_login_snapshot(&self, snap: &SnapshotBundle) -> Result<()> {
        accounts::validate_login_snapshot(snap)
    }

    fn validate_before_switch(&self, mgr: &AccountManager, target: &StoredAccount) -> Result<()> {
        if target.auth_kind == AccountAuthKind::Oauth
            && !accounts::has_clean_cursor_oauth_snapshot(mgr, &target.id)
        {
            return Err(AppError::unauthorized(
                "account.cursorOauthHasApiKey",
                "Saved credentials for this Cursor OAuth account are actually an API key rather than web OAuth login; click Re-login in Account Management to re-authorize",
            )
            .into());
        }
        Ok(())
    }

    fn preserve_history_on_switch(
        &self,
        _accounts: &AccountManager,
        cur: &SessionInfo,
        _to_acc: &StoredAccount,
        external_id: &str,
    ) -> bool {
        history::cursor_session_exists(external_id, cur.mode == SessionMode::Terminal)
    }

    fn post_capture(
        &self,
        mgr: &AccountManager,
        v: &mut AccountProfileView,
        label: Option<&str>,
    ) {
        if v.auth_kind != AccountAuthKind::ApiKey {
            return;
        }
        if let Some(stored) = mgr.get_stored(&self.id, &v.id) {
            if let Some(cfg) = &stored.api_config {
                if let Ok(Some((ident, raw_q))) = probe::verify_cursor_api_key(
                    &cfg.api_key,
                    Some(cfg.base_url.as_str()).filter(|s| !s.is_empty()),
                ) {
                    let auto_lbl = if label.map(str::trim).filter(|s| !s.is_empty()).is_none() {
                        ident.email.as_ref().map(|e| format!("{e} (API Key)"))
                    } else {
                        None
                    };
                    if let Ok(updated) = mgr.save(SaveAccountRequest {
                        id: Some(v.id.clone()),
                        label: auto_lbl,
                        verified_identity: Some(ident),
                        ..SaveAccountRequest::for_agent(self.id.clone())
                    }) {
                        *v = updated;
                    }
                    probe::cache_verified_cursor_quota(mgr.base_dir(), v, raw_q);
                }
            }
        }
    }

    fn verify_before_save(&self, req: &mut SaveAccountRequest) -> Result<Option<Value>> {
        if req.auth_kind.unwrap_or(AccountAuthKind::ApiKey) != AccountAuthKind::ApiKey {
            return Ok(None);
        }
        if let Some(cfg) = &req.api_config {
            let trimmed = cfg.api_key.trim();
            if !trimmed.is_empty() && trimmed != "********" {
                if let Some((ident, raw_q)) = probe::verify_cursor_api_key(
                    trimmed,
                    Some(cfg.base_url.as_str()).filter(|s| !s.trim().is_empty()),
                )? {
                    req.verified_identity = Some(ident);
                    return Ok(Some(raw_q));
                }
            }
        }
        Ok(None)
    }

    fn post_save(
        &self,
        mgr: &AccountManager,
        view: &AccountProfileView,
        verified: Option<Value>,
    ) {
        if let Some(raw_q) = verified {
            probe::cache_verified_cursor_quota(mgr.base_dir(), view, raw_q);
        }
    }
}

impl AiAgent for CursorAgent {
    fn id(&self) -> &AgentId {
        &self.id
    }
    fn display_name(&self) -> &str {
        "Cursor"
    }
    fn legacy_tool_kind(&self) -> Option<ToolKind> {
        Some(ToolKind::Cursor)
    }

    fn capabilities(&self, _settings: &DaemonSettings) -> AgentCapabilities {
        AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(PERMS_STRUCTURED, PERMS_TERMINAL),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability::default(),
            effort: false,
            model_config: true,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: yi_proto::SessionUsageMode::None,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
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
            update: update_cap("cursor-agent update", &["update"], None),
            resume_cli_template: Some("cursor-agent --resume {id}".into()),
            handoff_format_hint_key: None,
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

    fn common_install_dirs(&self, _home: &Path) -> Vec<PathBuf> {
        if cfg!(windows) {
            let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
            if local.is_empty() { vec![] } else { vec![PathBuf::from(local).join("cursor-agent")] }
        } else {
            vec![]
        }
    }

    fn binary_names(&self) -> &'static [&'static str] {
        BINARY_NAMES
    }

    fn forget_probes(&self) {
        clear_agent_version_cache();
    }

    fn native_memory_sources(
        &self,
        project_root: Option<&Path>,
        _home: &Path,
    ) -> Vec<crate::agents::NativeMemorySource> {
        let Some(root) = project_root else {
            return vec![];
        };
        vec![crate::agents::NativeMemorySource {
            source: "cursor-project",
            path: root.join(".cursor").join("rules"),
            scope: MemoryScope::Project,
            id_hint: None,
            is_dir: true,
        }]
    }

    fn resolve_program(&self, settings: &DaemonSettings) -> Result<PathBuf> {
        resolve_cursor_binary(settings).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "session.toolNotFound",
                format!("{ID} was not found on this machine"),
            )
            .param("tool", ID)
            .param("agent", ID)
            .into()
        })
    }

    fn detect_info(&self, settings: &DaemonSettings) -> AgentInfo {
        let resolved = resolve_cursor_binary_with_version(settings);
        let (path, version) = match resolved {
            Some((p, Some(cached_ver))) => (Some(p), cached_ver),
            Some((p, None)) => {
                let v = crate::tools::version_of(&p);
                (Some(p), v)
            }
            None => (None, None),
        };
        let oauth_isolation = self
            .accounts()
            .map(|a| a.oauth_isolation())
            .unwrap_or(AccountIsolation::HostActive);
        AgentInfo {
            id: self.id().clone(),
            display_name: self.display_name().to_string(),
            custom: false,
            enabled: true,
            available: path.is_some(),
            path: path.map(|p| p.display().to_string()),
            version,
            color: None,
            login_hint: None,
            oauth_isolation,
            account_count: 0,
            active_account_id: None,
            active_account_label: None,
            capabilities: self.capabilities(settings),
        }
    }

    fn inject_mcp(&self, servers: &[McpServerConfig], _extra_args: &mut Vec<String>) -> Vec<Value> {
        inject_acp_mcp(servers)
    }

    fn prepare_launch(&self, ctx: &mut LaunchContext<'_>) -> Result<()> {
        if let Some(res) = ctx.resolved_account {
            if res.auth_kind == AccountAuthKind::Oauth {
                accounts::ensure_cursor_oauth_host_clean(&ctx.hub.accounts, &res.id)?;
            }
        }
        if let Some(ext) = ctx.info.external_id.as_deref().filter(|s| !s.trim().is_empty()) {
            let to_terminal = ctx.info.mode == SessionMode::Terminal;
            if !history::cursor_session_exists(ext, to_terminal)
                && history::cursor_session_exists(ext, !to_terminal)
            {
                history::cursor_handoff(ext, &ctx.info.cwd, to_terminal).map_err(|e| {
                    AppError::i18n(
                        if to_terminal {
                            "session.cursorMigrateToTerminalFailed"
                        } else {
                            "session.cursorMigrateToChatFailed"
                        },
                        format!(
                            "Failed to migrate Cursor session to {} mode: {e:#}",
                            if to_terminal { "terminal" } else { "chat" }
                        ),
                    )
                    .param_cause("cause", error_detail_of(&e), format!("{e:#}"))
                })?;
            }
        }
        Ok(())
    }

    fn pre_send_check(&self, hub: &Hub, info: &SessionInfo) -> Result<()> {
        if let Some(res) = hub.accounts.resolve(&self.id, info.account_id.as_deref()) {
            if res.auth_kind == AccountAuthKind::Oauth {
                accounts::ensure_cursor_oauth_host_clean(&hub.accounts, &res.id)?;
            }
        }
        Ok(())
    }

    fn start_structured(&self, spec: StartSpec, em: Emitter, rx: mpsc::UnboundedReceiver<AdapterCmd>) {
        tokio::spawn(crate::adapters::acp::run_with_dialect(
            spec,
            em,
            rx,
            Box::new(crate::adapters::acp::CursorDialect::new()),
        ));
    }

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
            allow_handoff_on_compact: crate::adapters::acp::is_compact_command(text),
        }
    }

    fn needs_resume_account_handoff(&self, has_account: bool) -> bool {
        has_account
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_looks_like_grok_filters_grok_symlinks_and_npm_shims() {
        assert!(path_looks_like_grok(Path::new("/home/u/.grok/bin/agent")));
        assert!(path_looks_like_grok(Path::new(
            "/home/u/.grok/downloads/grok-linux-x86_64"
        )));
        assert!(path_looks_like_grok(Path::new(
            "/usr/local/lib/node_modules/@xai-official/grok/bin/agent"
        )));
        assert!(!path_looks_like_grok(Path::new("/usr/local/bin/cursor-agent")));
        assert!(!path_looks_like_grok(Path::new("/home/u/.local/bin/agent")));

        // Windows npm `.cmd` shim pointing at `@xai-official/grok` is detected without spawning cmd.exe.
        let tmp = tempfile::tempdir().unwrap();
        let grok_cmd = tmp.path().join("agent.cmd");
        std::fs::write(
            &grok_cmd,
            "@ECHO off\r\n\"%~dp0\\node_modules\\@xai-official\\grok\\bin\\grok.js\" %*\r\n",
        )
        .unwrap();
        assert!(path_looks_like_grok(&grok_cmd));

        let cursor_cmd = tmp.path().join("cursor-shim.cmd");
        std::fs::write(
            &cursor_cmd,
            "@ECHO off\r\n\"%~dp0\\cursor-agent.exe\" %*\r\n",
        )
        .unwrap();
        assert!(!path_looks_like_grok(&cursor_cmd));
    }

    #[test]
    fn windows_runnable_extension_check_rejects_extensionless_and_ps1_shims() {
        assert!(has_windows_runnable_extension(Path::new("C:\\bin\\agent.cmd")));
        assert!(has_windows_runnable_extension(Path::new("C:\\bin\\agent.EXE")));
        assert!(has_windows_runnable_extension(Path::new("C:\\bin\\agent.bat")));
        assert!(has_windows_runnable_extension(Path::new("C:\\bin\\agent.com")));
        assert!(!has_windows_runnable_extension(Path::new("C:\\bin\\agent")));
        assert!(!has_windows_runnable_extension(Path::new("C:\\bin\\agent.ps1")));
        assert!(!has_windows_runnable_extension(Path::new("C:\\bin\\agent.sh")));
    }

    #[test]
    fn negative_version_cache_expires_and_forget_probes_clears_cache() {
        let t0 = Instant::now();
        let positive = CachedAgentVersion {
            version: Some("1.0.0".into()),
            cached_at: t0,
        };
        assert!(positive.is_fresh(t0 + Duration::from_secs(3600)));

        let neg = CachedAgentVersion {
            version: None,
            cached_at: t0,
        };
        assert!(neg.is_fresh(t0 + Duration::from_secs(5)));
        assert!(!neg.is_fresh(t0 + AGENT_VERSION_NEGATIVE_TTL + Duration::from_secs(1)));

        let cache = AGENT_VERSION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        cache.lock().unwrap().insert(
            AgentVersionCacheKey {
                path: PathBuf::from("/tmp/fake-agent-cache-test"),
                mtime_nanos: 1,
                len: 2,
            },
            neg,
        );
        CursorAgent::new().forget_probes();
        assert!(cache.lock().unwrap().is_empty());
    }
}
