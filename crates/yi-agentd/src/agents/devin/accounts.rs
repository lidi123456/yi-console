//! Devin CLI multi-account driver (`HostActive` OAuth snapshots of `credentials.toml` +
//! `--force-manual-token-flow` / terminal login flows, plus session-isolated `WINDSURF_API_KEY`
//! and optional `WINDSURF_API_SERVER_URL` API key profiles).

use crate::accounts::{
    find_matching_api_key, AccountDriverCapabilities, AccountLaunchSpec, AccountManager,
    CapturedAccount, HostLockGuard, LoginCommandSpec, LoginTransport, SnapshotBundle,
    StoredAccount,
};
use crate::agents::AgentAccountDriver;
use anyhow::{bail, Result};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use yi_proto::{
    error_codes, AccountAuthKind, AccountIdentity, AccountIsolation, AgentAuthSchema, AgentId,
    AgentLoginFlowSpec, ApiKeyConfig, ApiKeyFieldSpec, ApiKeyFormSpec, AppError, LoginDialogKind,
    ToolNativeStatus,
};

/// Canonical logical snapshot key for Devin's `credentials.toml` across all platforms.
pub(crate) const CREDENTIALS_SNAPSHOT_KEY: &str = ".local/share/devin/credentials.toml";

const NATIVE_ENV_OVERRIDE_VARS: &[&str] = &["WINDSURF_API_KEY", "WINDSURF_API_SERVER_URL"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ParsedDevinCredentials {
    pub(crate) windsurf_api_key: String,
    pub(crate) api_server_url: Option<String>,
    pub(crate) devin_webapp_host: Option<String>,
    pub(crate) devin_api_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DevinStatusIdentity {
    pub(crate) email: Option<String>,
    pub(crate) plan: Option<String>,
    pub(crate) workspace: Option<String>,
}

/// Process-local cache of `devin auth status --process-model in-process` results keyed by
/// SHA-256 `account_key` (including negative `None` entries so offline/failed runs never repeat).
static DEVIN_STATUS_CACHE: Mutex<BTreeMap<String, Option<DevinStatusIdentity>>> =
    Mutex::new(BTreeMap::new());

fn resolve_dir_with_env(
    home_dir: &Path,
    is_host_home: bool,
    env_override: Option<&str>,
    subdir: &str,
    default_rel: &[&str],
) -> PathBuf {
    if is_host_home {
        if let Some(raw) = env_override {
            let p = PathBuf::from(raw.trim());
            if p.is_absolute() {
                return p.join(subdir);
            }
        }
    }
    let mut out = home_dir.to_path_buf();
    for seg in default_rel {
        out.push(seg);
    }
    out.push(subdir);
    out
}

pub(crate) fn devin_data_dir_for(home_dir: &Path) -> PathBuf {
    let is_host = home_dir == crate::paths::home();
    #[cfg(windows)]
    {
        let env = is_host
            .then(|| crate::tools::host_env_var("APPDATA"))
            .flatten();
        resolve_dir_with_env(
            home_dir,
            is_host,
            env.as_deref(),
            "devin",
            &["AppData", "Roaming"],
        )
    }
    #[cfg(not(windows))]
    {
        let env = is_host
            .then(|| crate::tools::host_env_var("XDG_DATA_HOME"))
            .flatten();
        resolve_dir_with_env(
            home_dir,
            is_host,
            env.as_deref(),
            "devin",
            &[".local", "share"],
        )
    }
}

pub(crate) fn devin_config_dir_for(home_dir: &Path) -> PathBuf {
    let is_host = home_dir == crate::paths::home();
    #[cfg(windows)]
    {
        let env = is_host
            .then(|| crate::tools::host_env_var("APPDATA"))
            .flatten();
        resolve_dir_with_env(
            home_dir,
            is_host,
            env.as_deref(),
            "devin",
            &["AppData", "Roaming"],
        )
    }
    #[cfg(not(windows))]
    {
        let env = is_host
            .then(|| crate::tools::host_env_var("XDG_CONFIG_HOME"))
            .flatten();
        resolve_dir_with_env(home_dir, is_host, env.as_deref(), "devin", &[".config"])
    }
}

pub(crate) fn cognition_config_dir_for(home_dir: &Path) -> PathBuf {
    let is_host = home_dir == crate::paths::home();
    #[cfg(windows)]
    {
        let env = is_host
            .then(|| crate::tools::host_env_var("APPDATA"))
            .flatten();
        resolve_dir_with_env(
            home_dir,
            is_host,
            env.as_deref(),
            "cognition",
            &["AppData", "Roaming"],
        )
    }
    #[cfg(not(windows))]
    {
        let env = is_host
            .then(|| crate::tools::host_env_var("XDG_CONFIG_HOME"))
            .flatten();
        resolve_dir_with_env(home_dir, is_host, env.as_deref(), "cognition", &[".config"])
    }
}

/// Only snapshot `credentials.toml` (never `config.json` or `mcp_config.json`).
pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    vec![(
        CREDENTIALS_SNAPSHOT_KEY.into(),
        devin_data_dir_for(home_dir).join("credentials.toml"),
    )]
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    NATIVE_ENV_OVERRIDE_VARS
}

fn strip_toml_inline_comment(s: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &s[..idx],
                _ => {}
            }
        }
    }
    s
}

fn unquote_toml_str(s: &str) -> String {
    let trimmed = strip_toml_inline_comment(s).trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        serde_json::from_str::<String>(trimmed)
            .unwrap_or_else(|_| trimmed[1..trimmed.len() - 1].to_string())
    } else if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parse top-level keys of Devin's `credentials.toml` (`CredentialsFile`).
/// Stops reading once any `[section]` table header is encountered.
pub(crate) fn parse_credentials_toml(raw: &str) -> Option<ParsedDevinCredentials> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut out = ParsedDevinCredentials::default();
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            break;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = unquote_toml_str(v);
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        match key {
            "windsurf_api_key" => out.windsurf_api_key = val.to_string(),
            "api_server_url" => out.api_server_url = Some(val.to_string()),
            "devin_webapp_host" => out.devin_webapp_host = Some(val.to_string()),
            "devin_api_url" => out.devin_api_url = Some(val.to_string()),
            _ => {}
        }
    }
    (!out.windsurf_api_key.is_empty()).then_some(out)
}

/// Compute a non-sensitive, deterministic `account_key` (`"devin:<24hex>"`) from a SHA-256 digest
/// of `api_server_url` and `windsurf_api_key`. Never exposes plaintext key material.
pub(crate) fn credential_account_key(cred: &ParsedDevinCredentials) -> String {
    let mut h = Sha256::new();
    h.update(b"devin-cred-v1\0");
    h.update(
        cred.api_server_url
            .as_deref()
            .unwrap_or("")
            .trim()
            .as_bytes(),
    );
    h.update(b"\0");
    h.update(cred.windsurf_api_key.trim().as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("devin:{}", &hex[..24])
}

fn normalize_host(raw: &str) -> Option<String> {
    let s = raw.trim();
    let stripped = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s)
        .trim_end_matches('/');
    (!stripped.is_empty()).then(|| stripped.to_string())
}

fn extract_url_host(raw: &str) -> Option<String> {
    let host_and_path = normalize_host(raw)?;
    let host = host_and_path
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    (!host.is_empty()).then(|| host.to_string())
}

fn workspace_from_cred(cred: &ParsedDevinCredentials) -> Option<String> {
    cred.devin_webapp_host
        .as_deref()
        .and_then(normalize_host)
        .or_else(|| cred.api_server_url.as_deref().and_then(extract_url_host))
}

fn extract_snapshot_credentials(snap: &SnapshotBundle) -> Option<ParsedDevinCredentials> {
    for (rel, b64) in &snap.files {
        let norm = rel.replace('\\', "/");
        if norm == "credentials.toml" || norm.ends_with("/credentials.toml") {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                if let Ok(raw) = std::str::from_utf8(&bytes) {
                    if let Some(cred) = parse_credentials_toml(raw) {
                        return Some(cred);
                    }
                }
            }
        }
    }
    None
}

/// Parse multi-section `devin auth status --process-model in-process` stdout.
/// Supports real `devin 3000.17.20` indented key-value sections (`Email:`, `Plan:`, `Tier:`,
/// `Primary org:`, `Devin webapp:`), ignores error/unavailable lines, and keeps a fallback for
/// single-line `"Logged in as <who>"` formats.
pub(crate) fn parse_auth_status_output(stdout: &str) -> Option<DevinStatusIdentity> {
    let mut email: Option<String> = None;
    let mut plan: Option<String> = None;
    let mut tier: Option<String> = None;
    let mut primary_org: Option<String> = None;
    let mut webapp: Option<String> = None;
    let mut logged_in_as: Option<String> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if low.starts_with("not logged in") {
            return None;
        }
        if low.starts_with("failed to fetch from server:")
            || low.starts_with("unavailable:")
            || low.starts_with("error:")
        {
            continue;
        }
        if let Some(idx) = low.find("logged in as ") {
            let candidate = line[idx + "logged in as ".len()..]
                .trim()
                .trim_end_matches('.')
                .trim();
            if !candidate.is_empty() && logged_in_as.is_none() {
                logged_in_as = Some(candidate.to_string());
            }
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "email" => {
                if email.is_none() {
                    email = Some(val.to_string());
                }
            }
            "plan" => {
                if plan.is_none() {
                    plan = Some(val.to_string());
                }
            }
            "tier" => {
                if tier.is_none() {
                    tier = Some(val.to_string());
                }
            }
            "primary org" => {
                if primary_org.is_none() {
                    primary_org = Some(val.to_string());
                }
            }
            "devin webapp" => {
                if webapp.is_none() {
                    webapp = normalize_host(val);
                }
            }
            _ => {}
        }
    }

    let final_email = email.or(logged_in_as);
    let final_plan = plan.or(tier);
    let final_workspace = primary_org.or(webapp);

    if final_email.is_none() && final_plan.is_none() && final_workspace.is_none() {
        return None;
    }

    Some(DevinStatusIdentity {
        email: final_email,
        plan: final_plan,
        workspace: final_workspace,
    })
}

fn run_devin_auth_status(program: &Path, home: Option<&Path>) -> Option<DevinStatusIdentity> {
    let args = [
        "auth".to_string(),
        "status".to_string(),
        "--process-model".to_string(),
        "in-process".to_string(),
    ];
    let mut cmd = crate::adapters::std_command(program, &args);
    cmd.env_remove("WINDSURF_API_KEY")
        .env_remove("WINDSURF_API_SERVER_URL");
    if let Some(h) = home {
        cmd.env("HOME", h)
            .env("USERPROFILE", h)
            .env("APPDATA", h.join("AppData").join("Roaming"))
            .env("LOCALAPPDATA", h.join("AppData").join("Local"))
            .env("XDG_DATA_HOME", h.join(".local").join("share"))
            .env("XDG_CONFIG_HOME", h.join(".config"))
            .env_remove("HOMEDRIVE")
            .env_remove("HOMEPATH");
    }
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let bytes = crate::tools::run_with_timeout(&mut cmd, std::time::Duration::from_secs(5))?;
    let out = String::from_utf8_lossy(&bytes);
    parse_auth_status_output(&out)
}

/// Best-effort enrichment via `devin auth status --process-model in-process` (5 s cap +
/// process-local negative caching). Never spawns subprocesses for non-host test homes when
/// `home` is `None`.
pub(crate) fn on_snapshot_captured(
    mgr: &AccountManager,
    snap: &SnapshotBundle,
    home: Option<&Path>,
    program: Option<PathBuf>,
) {
    if home.is_none() && mgr.home_dir() != crate::paths::home() {
        return;
    }
    let Some(program) = program.as_deref() else {
        return;
    };
    let Some(cred) = extract_snapshot_credentials(snap) else {
        return;
    };
    let key = credential_account_key(&cred);
    if DEVIN_STATUS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&key)
    {
        return;
    }
    let identity = run_devin_auth_status(program, home);
    DEVIN_STATUS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, identity);
}

fn identity_from_credentials(cred: &ParsedDevinCredentials) -> AccountIdentity {
    let account_key = credential_account_key(cred);
    let cred_workspace = workspace_from_cred(cred);
    let cached = DEVIN_STATUS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&account_key)
        .cloned()
        .flatten();
    if let Some(st) = cached {
        AccountIdentity {
            email: st.email,
            account_key: Some(account_key),
            plan: st.plan,
            workspace: st.workspace.or(cred_workspace),
        }
    } else {
        AccountIdentity {
            email: None,
            account_key: Some(account_key),
            plan: None,
            workspace: cred_workspace,
        }
    }
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    let Some(cred) = extract_snapshot_credentials(snap) else {
        return AccountIdentity::default();
    };
    identity_from_credentials(&cred)
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    for rel in [
        ".local/share/devin/credentials.toml",
        "AppData/Roaming/devin/credentials.toml",
        "AppData/Local/devin/credentials.toml",
        "data/devin/credentials.toml",
    ] {
        if let Ok(raw) = std::fs::read_to_string(dir.join(rel)) {
            if let Some(cred) = parse_credentials_toml(&raw) {
                return identity_from_credentials(&cred);
            }
        }
    }
    AccountIdentity::default()
}

pub(crate) fn validate_snapshot(snap: &SnapshotBundle) -> Result<()> {
    if extract_snapshot_credentials(snap).is_some() {
        return Ok(());
    }
    bail!(AppError::unauthorized(
        "account.loginNoCredentialsFile",
        "Devin credentials.toml is missing a valid windsurf_api_key",
    ))
}

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
    AccountDriverCapabilities {
        oauth_isolation: AccountIsolation::HostActive,
        supports_oauth: true,
        supports_api_key: true,
        supports_device_auth: false,
        supports_interactive_login: true,
    }
}

pub(crate) fn auth_schema() -> AgentAuthSchema {
    AgentAuthSchema {
        oauth_label_key: "authOauth".into(),
        api_key_label_key: "authApiKey".into(),
        isolation_chip_key: None,
        login_flows: vec![
            AgentLoginFlowSpec {
                id: "manual".into(),
                mode: Some("manual".into()),
                dialog_kind: LoginDialogKind::Paste,
                title_key: "optLoginDevinManual".into(),
                subtitle_key: Some("optLoginDevinManualSub".into()),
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
                title_key: "optLoginDevinTerminal".into(),
                subtitle_key: Some("optLoginDevinTerminalSub".into()),
                icon: "terminal".into(),
                local_only: false,
                terminal_command: Some("devin auth login --process-model in-process".into()),
                terminal_title_key: Some("terminalTitleDevin".into()),
                terminal_step_key: Some("terminalStep2Devin".into()),
                terminal_note_key: Some("devinTerminalNote".into()),
            },
        ],
        relogin_mode: Some("manual".into()),
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("WINDSURF_API_KEY".into()),
                label: None,
                title_key: None,
                placeholder: Some("sk-ws-...".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("WINDSURF_API_SERVER_URL".into()),
                label: None,
                title_key: None,
                placeholder: Some("https://server.codeium.com".into()),
                advanced: true,
            }),
            model: None,
            auth_token: None,
            supports_provider: false,
            key_only: false,
            hint_key: Some("optApiKeyDevinSub".into()),
            name_title_key: None,
            add_title_key: Some("optApiKeyDevin".into()),
            add_subtitle_key: Some("optApiKeyDevinSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

pub(crate) fn login_command() -> LoginCommandSpec {
    LoginCommandSpec {
        args: vec![
            "auth".into(),
            "login".into(),
            "--force-manual-token-flow".into(),
            "--process-model".into(),
            "in-process".into(),
        ],
        transport: LoginTransport::Pty,
        env_set: vec![],
        env_unset: vec![
            "WINDSURF_API_KEY".into(),
            "WINDSURF_API_SERVER_URL".into(),
        ],
    }
}

pub(crate) fn resolve_launch(acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset = Vec::new();

    match acc.auth_kind {
        AccountAuthKind::Oauth => {
            // Mask host Windsurf env overrides so they never hijack the active OAuth snapshot.
            env_unset.extend([
                "WINDSURF_API_KEY".into(),
                "WINDSURF_API_SERVER_URL".into(),
            ]);
            AccountLaunchSpec {
                env,
                env_unset,
                data_dir: None,
                auth_method: None,
                extra_fingerprint: None,
            }
        }
        AccountAuthKind::ApiKey => {
            // Do not override global XDG_* / APPDATA so child shells (git/cargo/npm/gh) stay clean;
            // `--process-model in-process` + `WINDSURF_API_KEY` isolates auth per process.
            let mut fp_parts = Vec::new();
            if let Some(cfg) = &acc.api_config {
                let key = cfg.api_key.trim();
                if !key.is_empty() {
                    env.insert("WINDSURF_API_KEY".into(), key.to_string());
                } else {
                    env_unset.push("WINDSURF_API_KEY".into());
                }
                let url = cfg.base_url.trim();
                if !url.is_empty() {
                    env.insert("WINDSURF_API_SERVER_URL".into(), url.to_string());
                    fp_parts.push(format!("url={url}"));
                } else {
                    env_unset.push("WINDSURF_API_SERVER_URL".into());
                }
                for (k, v) in &cfg.extra_env {
                    let kk = k.trim();
                    if !kk.is_empty() {
                        env.insert(kk.to_string(), v.clone());
                        fp_parts.push(format!("{kk}={v}"));
                    }
                }
            } else {
                env_unset.push("WINDSURF_API_KEY".into());
                env_unset.push("WINDSURF_API_SERVER_URL".into());
            }

            let extra_fingerprint = (!fp_parts.is_empty()).then(|| fp_parts.join("|"));
            AccountLaunchSpec {
                env,
                env_unset,
                data_dir: None,
                auth_method: None,
                extra_fingerprint,
            }
        }
    }
}

fn host_has_valid_credentials(home_dir: &Path) -> bool {
    host_auth_paths(home_dir).into_iter().any(|(_, path)| {
        std::fs::read_to_string(&path)
            .ok()
            .as_deref()
            .and_then(parse_credentials_toml)
            .is_some()
    })
}

pub(crate) fn probe_native_status<D: AgentAccountDriver + ?Sized>(
    mgr: &AccountManager,
    agent: &AgentId,
    driver: &D,
    accounts: &[StoredAccount],
    active_id: Option<&str>,
) -> ToolNativeStatus {
    let mut st = mgr.probe_native_status_default(agent, driver, accounts, active_id);
    if st.logged_in && !host_has_valid_credentials(mgr.home_dir()) {
        st.logged_in = false;
        st.auth_method = None;
        st.email = None;
        st.plan = None;
        st.matched_account_id = None;
        st.has_local_oauth = false;
        st.detail = Some("No system login credentials detected".into());
        st.detail_i18n = Some(yi_proto::ErrorDetail::new("account.nativeNoCredentials"));
    }
    if let Some(key) = mgr
        .host_env("WINDSURF_API_KEY")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        let has_local_oauth = st.logged_in && st.auth_method.as_deref() == Some("oauth");
        let env_matched = find_matching_api_key(accounts, &key);
        let env_email = env_matched
            .as_deref()
            .and_then(|id| accounts.iter().find(|a| a.id == id))
            .and_then(|a| a.identity.email.clone());
        st.logged_in = true;
        st.auth_method = Some("env_api_key".into());
        st.email = env_email;
        st.plan = Some("api-key".into());
        st.matched_account_id = env_matched.clone();
        st.env_api_key_matched_id = env_matched;
        st.has_local_oauth = has_local_oauth;
        st.detail = None;
        st.detail_i18n = None;
    }
    st
}

pub(crate) fn capture_host<D: AgentAccountDriver + ?Sized>(
    mgr: &AccountManager,
    host: &HostLockGuard<'_>,
    driver: &D,
    source: Option<&str>,
) -> Result<CapturedAccount> {
    let want_api_key = source == Some("apiKey");
    let want_oauth = source == Some("oauth");

    let env_key = mgr
        .host_env("WINDSURF_API_KEY")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let build_api_key = |key: String| {
        let base_url = mgr.host_env("WINDSURF_API_SERVER_URL").unwrap_or_default();
        CapturedAccount {
            auth_kind: AccountAuthKind::ApiKey,
            identity: AccountIdentity {
                plan: Some("api-key".into()),
                ..Default::default()
            },
            api_config: Some(ApiKeyConfig {
                api_key: key,
                base_url,
                ..Default::default()
            }),
            snapshot: None,
            set_active: false,
        }
    };

    if want_api_key {
        if let Some(key) = env_key {
            return Ok(build_api_key(key));
        }
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.devinNotLoggedIn",
            "WINDSURF_API_KEY is not set on this machine.",
        ));
    }
    if !want_oauth {
        if let Some(key) = env_key {
            return Ok(build_api_key(key));
        }
    }

    let snap = host.take_snapshot(driver)?;
    if !snap.is_empty() {
        // Validate credentials.toml before invoking `on_snapshot_captured` so corrupt/empty
        // snapshots never spawn `devin auth status`.
        driver.validate_login_snapshot(&snap)?;
        driver.on_snapshot_captured(mgr, &snap, None);
        let identity = driver.parse_host_identity(mgr, &snap);
        return Ok(CapturedAccount {
            auth_kind: AccountAuthKind::Oauth,
            identity,
            api_config: None,
            snapshot: Some(snap),
            set_active: true,
        });
    }

    bail!(AppError::coded(
        error_codes::NOT_FOUND,
        "account.devinNotLoggedIn",
        "No Devin credentials found in credentials.toml or WINDSURF_API_KEY. Run `devin auth login --force-manual-token-flow --process-model in-process` or set WINDSURF_API_KEY first.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::SaveAccountRequest;
    use crate::agents::AgentRegistry;
    use std::sync::Arc;

    fn snapshot_with_toml(content: &str) -> SnapshotBundle {
        let mut files = BTreeMap::new();
        files.insert(
            CREDENTIALS_SNAPSHOT_KEY.to_string(),
            base64::engine::general_purpose::STANDARD.encode(content.as_bytes()),
        );
        SnapshotBundle {
            files,
            keyring: vec![],
            db_rows: vec![],
            profile_files: BTreeMap::new(),
        }
    }

    #[test]
    fn parses_real_credentials_toml_and_hashes_account_key_without_leaking_secret() {
        let secret = "sk-ws-real-secret-token-abcdef123456";
        let raw = format!(
            r#"
# Devin CLI credentials
windsurf_api_key = "{secret}" # inline comment
api_server_url = "https://enterprise.example.com/api"
devin_webapp_host = "https://app.devin.ai/"

[nested]
windsurf_api_key = "ignored-in-section"
"#
        );
        let cred = parse_credentials_toml(&raw).expect("valid credentials");
        assert_eq!(cred.windsurf_api_key, secret);
        assert_eq!(
            cred.api_server_url.as_deref(),
            Some("https://enterprise.example.com/api")
        );
        assert_eq!(
            cred.devin_webapp_host.as_deref(),
            Some("https://app.devin.ai/")
        );

        let key1 = credential_account_key(&cred);
        assert!(key1.starts_with("devin:"), "{key1}");
        assert_eq!(key1.len(), "devin:".len() + 24);
        assert!(!key1.contains(secret));
        assert!(!key1.contains("sk-ws"));
        assert!(!key1.contains("abcdef123456"));

        let mut cred2 = cred.clone();
        cred2.windsurf_api_key = "sk-ws-different-key-999999".into();
        assert_ne!(key1, credential_account_key(&cred2));

        let snap = snapshot_with_toml(&raw);
        assert!(validate_snapshot(&snap).is_ok());
        let id = parse_host_identity(&snap);
        assert_eq!(id.account_key.as_deref(), Some(key1.as_str()));
        assert_eq!(id.workspace.as_deref(), Some("app.devin.ai"));
        assert_eq!(id.email, None);
    }

    #[test]
    fn validate_snapshot_rejects_missing_or_empty_windsurf_api_key() {
        let empty_snap = snapshot_with_toml("devin_webapp_host = \"https://app.devin.ai\"\n");
        assert!(validate_snapshot(&empty_snap).is_err());

        let blank_key = snapshot_with_toml("windsurf_api_key = \"   \"\n");
        assert!(validate_snapshot(&blank_key).is_err());
    }

    #[test]
    fn parse_auth_status_output_handles_multiline_and_offline_degraded_formats() {
        let full = r#"
Logged in (via Devin).

Credentials:
  File:              /home/alice/.local/share/devin/credentials.toml
  Devin webapp:      https://app.devin.ai/

User / team info:
  Email:             alice@acme.dev
  Plan:              Team
  Tier:              Pro
  Primary org:       Acme Engineering
"#;
        let parsed = parse_auth_status_output(full).expect("parsed full status");
        assert_eq!(parsed.email.as_deref(), Some("alice@acme.dev"));
        assert_eq!(parsed.plan.as_deref(), Some("Team"));
        assert_eq!(parsed.workspace.as_deref(), Some("Acme Engineering"));

        let tier_only = r#"
Credentials:
  Devin webapp: https://app.devin.ai
User / team info:
  Email: bob@example.com
  Tier: Enterprise
"#;
        let parsed2 = parse_auth_status_output(tier_only).expect("parsed tier fallback");
        assert_eq!(parsed2.email.as_deref(), Some("bob@example.com"));
        assert_eq!(parsed2.plan.as_deref(), Some("Enterprise"));
        assert_eq!(parsed2.workspace.as_deref(), Some("app.devin.ai"));

        let offline = r#"
Logged in (via Devin).

Credentials:
  File:              C:\Users\alice\AppData\Roaming\devin\credentials.toml
  Devin webapp:      https://app.devin.ai

User / team info:
  Failed to fetch from server: connection refused
  Unavailable:       offline mock
"#;
        let parsed3 = parse_auth_status_output(offline).expect("parsed offline webapp");
        assert_eq!(parsed3.email, None);
        assert_eq!(parsed3.plan, None);
        assert_eq!(parsed3.workspace.as_deref(), Some("app.devin.ai"));

        let failed_only = "Not logged in.\n  Failed to fetch from server: 401\n  Unavailable: none\n";
        assert_eq!(parse_auth_status_output(failed_only), None);

        let fallback = "Logged in as legacy@devin.ai.\n";
        let parsed4 = parse_auth_status_output(fallback).expect("legacy fallback");
        assert_eq!(parsed4.email.as_deref(), Some("legacy@devin.ai"));
    }

    #[test]
    fn on_snapshot_captured_skips_non_host_test_home_without_spawning() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = AccountManager::with_dirs(
            Arc::new(AgentRegistry::new(false)),
            tmp.path().join("base"),
            tmp.path().join("fake-home"),
        );
        let secret = "sk-ws-non-host-guard-test-unique-001";
        let snap = snapshot_with_toml(&format!("windsurf_api_key = \"{secret}\"\n"));
        let cred = extract_snapshot_credentials(&snap).unwrap();
        let key = credential_account_key(&cred);

        // Pass an obviously invalid executable path; guard must return before touching it or cache.
        on_snapshot_captured(
            &mgr,
            &snap,
            None,
            Some(PathBuf::from("/nonexistent/devin-should-not-spawn")),
        );
        assert!(
            !DEVIN_STATUS_CACHE.lock().unwrap().contains_key(&key),
            "non-host test home must return early without spawning or mutating cache"
        );
    }

    #[test]
    fn resolves_platform_dirs_with_absolute_override_and_ignores_relative_or_staging() {
        let host = PathBuf::from(if cfg!(windows) { r"C:\Users\alice" } else { "/home/alice" });
        let abs_override = if cfg!(windows) {
            r"D:\CustomAppData"
        } else {
            "/opt/xdg"
        };
        let rel_override = "relative/path";

        assert_eq!(
            resolve_dir_with_env(&host, true, Some(abs_override), "devin", &[".local", "share"]),
            PathBuf::from(abs_override).join("devin")
        );
        assert_eq!(
            resolve_dir_with_env(&host, true, Some(rel_override), "devin", &[".local", "share"]),
            host.join(".local").join("share").join("devin")
        );
        assert_eq!(
            resolve_dir_with_env(&host, false, Some(abs_override), "devin", &[".local", "share"]),
            host.join(".local").join("share").join("devin")
        );

        let fake_staging = PathBuf::from(if cfg!(windows) {
            r"C:\Temp\login-home"
        } else {
            "/tmp/login-home"
        });
        #[cfg(windows)]
        {
            assert_eq!(
                devin_data_dir_for(&fake_staging),
                fake_staging.join("AppData").join("Roaming").join("devin")
            );
            assert_eq!(
                devin_config_dir_for(&fake_staging),
                fake_staging.join("AppData").join("Roaming").join("devin")
            );
            assert_eq!(
                cognition_config_dir_for(&fake_staging),
                fake_staging.join("AppData").join("Roaming").join("cognition")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                devin_data_dir_for(&fake_staging),
                fake_staging.join(".local").join("share").join("devin")
            );
            assert_eq!(
                devin_config_dir_for(&fake_staging),
                fake_staging.join(".config").join("devin")
            );
            assert_eq!(
                cognition_config_dir_for(&fake_staging),
                fake_staging.join(".config").join("cognition")
            );
        }
    }

    #[test]
    fn resolve_launch_and_login_command_enforce_env_isolation_and_in_process_flag() {
        let cmd = login_command();
        assert_eq!(
            cmd.args,
            vec![
                "auth",
                "login",
                "--force-manual-token-flow",
                "--process-model",
                "in-process",
            ]
        );
        assert_eq!(cmd.transport, LoginTransport::Pty);
        assert!(cmd.env_unset.contains(&"WINDSURF_API_KEY".to_string()));
        assert!(cmd
            .env_unset
            .contains(&"WINDSURF_API_SERVER_URL".to_string()));

        let oauth_acc = StoredAccount {
            id: "a1".into(),
            agent: AgentId::builtin(crate::agents::devin::ID),
            label: "Devin OAuth".into(),
            auth_kind: AccountAuthKind::Oauth,
            priority: 0,
            allow_auto_failover: true,
            identity: AccountIdentity::default(),
            api_config: None,
            updated_at: 0,
        };
        let oauth_spec = resolve_launch(&oauth_acc);
        assert!(oauth_spec.env.is_empty());
        assert!(oauth_spec.env_unset.contains(&"WINDSURF_API_KEY".to_string()));
        assert!(oauth_spec
            .env_unset
            .contains(&"WINDSURF_API_SERVER_URL".to_string()));

        let api_default_url = StoredAccount {
            id: "a2".into(),
            agent: AgentId::builtin(crate::agents::devin::ID),
            label: "Devin Key".into(),
            auth_kind: AccountAuthKind::ApiKey,
            priority: 0,
            allow_auto_failover: false,
            identity: AccountIdentity::default(),
            api_config: Some(ApiKeyConfig {
                api_key: "sk-ws-valid-1".into(),
                base_url: String::new(),
                ..Default::default()
            }),
            updated_at: 0,
        };
        let spec_default = resolve_launch(&api_default_url);
        assert_eq!(
            spec_default.env.get("WINDSURF_API_KEY").map(String::as_str),
            Some("sk-ws-valid-1")
        );
        assert!(!spec_default.env.contains_key("WINDSURF_API_SERVER_URL"));
        assert!(!spec_default.env.contains_key("XDG_CONFIG_HOME"));
        assert!(!spec_default.env.contains_key("XDG_DATA_HOME"));
        assert!(spec_default
            .env_unset
            .contains(&"WINDSURF_API_SERVER_URL".to_string()));

        let api_enterprise = StoredAccount {
            api_config: Some(ApiKeyConfig {
                api_key: "sk-ws-ent-1".into(),
                base_url: "https://windsurf.corp.internal".into(),
                ..Default::default()
            }),
            ..api_default_url
        };
        let spec_ent = resolve_launch(&api_enterprise);
        assert_eq!(
            spec_ent
                .env
                .get("WINDSURF_API_SERVER_URL")
                .map(String::as_str),
            Some("https://windsurf.corp.internal")
        );
        assert!(!spec_ent
            .env_unset
            .contains(&"WINDSURF_API_SERVER_URL".to_string()));
        assert!(spec_ent.extra_fingerprint.is_some());
    }

    #[test]
    fn account_manager_full_lifecycle_and_capture_work_without_tool_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        let cred_path = devin_data_dir_for(&fake_home).join("credentials.toml");
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cred_path,
            "windsurf_api_key = \"sk-ws-host-oauth-lifecycle-1\"\ndevin_webapp_host = \"https://app.devin.ai\"\n",
        )
        .unwrap();

        let mgr = AccountManager::with_dirs(
            Arc::new(AgentRegistry::new(false)),
            tmp.path().join("base"),
            fake_home.clone(),
        );
        mgr.set_test_env(&[]);
        let devin = AgentId::builtin(crate::agents::devin::ID);

        // Native status detects host OAuth credentials
        let summary0 = mgr
            .list(Some(&devin), &std::collections::HashMap::new(), &|_, _| None, true)
            .into_iter()
            .next()
            .unwrap();
        let ns0 = summary0.native_status.as_ref().expect("native_status");
        assert!(ns0.logged_in);
        assert_eq!(ns0.auth_method.as_deref(), Some("oauth"));

        // Capture host OAuth
        let captured = mgr
            .capture_with_source(&devin, Some("Host OAuth"), Some("oauth"))
            .unwrap();
        assert_eq!(captured.auth_kind, AccountAuthKind::Oauth);
        assert_eq!(captured.identity.workspace.as_deref(), Some("app.devin.ai"));
        assert!(captured.active);

        // Save API key account, activate it, export/import, and delete
        let saved = mgr
            .save(SaveAccountRequest {
                agent: devin.clone(),
                id: None,
                label: Some("Enterprise Key".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                priority: None,
                allow_auto_failover: Some(false),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-ws-ent-lifecycle".into(),
                    base_url: "https://windsurf.corp.example".into(),
                    ..Default::default()
                }),
                activate: false,
                verified_identity: None,
            })
            .unwrap();
        assert_eq!(saved.auth_kind, AccountAuthKind::ApiKey);

        let activated = mgr.activate(&devin, &saved.id).unwrap();
        assert!(activated.account.active);

        let bundle = mgr.export_bundle(&devin, &saved.id).unwrap();
        let imported = mgr.import_bundle(bundle).unwrap();
        assert_eq!(imported.auth_kind, AccountAuthKind::ApiKey);

        // Switch back to HostActive OAuth account and verify credentials.toml restored
        let back = mgr.activate(&devin, &captured.id).unwrap();
        assert!(back.account.active);
        let restored_raw = std::fs::read_to_string(&cred_path).unwrap();
        assert!(restored_raw.contains("sk-ws-host-oauth-lifecycle-1"));

        mgr.delete(&devin, &imported.id).unwrap();
        let list_after = mgr
            .list(Some(&devin), &std::collections::HashMap::new(), &|_, _| None, false)
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(list_after.accounts.len(), 2);
    }

    #[test]
    fn probe_native_status_and_capture_host_handle_env_key_oauth_and_missing_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        let mgr = AccountManager::with_dirs(
            Arc::new(AgentRegistry::new(false)),
            tmp.path().join("base"),
            fake_home.clone(),
        );
        let devin = AgentId::builtin(crate::agents::devin::ID);

        // 1. Neither env key nor credentials.toml -> capture fails with account.devinNotLoggedIn
        mgr.set_test_env(&[]);
        let err = mgr.capture_with_source(&devin, None, None).unwrap_err();
        let app_err = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(
            app_err.detail.as_ref().expect("detail").key,
            "account.devinNotLoggedIn"
        );

        // 2. Write host credentials.toml AND set WINDSURF_API_KEY + WINDSURF_API_SERVER_URL
        let cred_path = devin_data_dir_for(&fake_home).join("credentials.toml");
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cred_path,
            "windsurf_api_key = \"sk-ws-host-oauth-mix-1\"\ndevin_webapp_host = \"https://app.devin.ai\"\n",
        )
        .unwrap();
        mgr.set_test_env(&[
            ("WINDSURF_API_KEY", "sk-ws-env-mix-1"),
            ("WINDSURF_API_SERVER_URL", "https://ent.windsurf.test"),
        ]);

        // Save an API key matching WINDSURF_API_KEY so probe_native_status matches it
        let saved_key = mgr
            .save(SaveAccountRequest {
                agent: devin.clone(),
                id: None,
                label: Some("Env Matched Key".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                priority: None,
                allow_auto_failover: Some(false),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-ws-env-mix-1".into(),
                    base_url: "https://ent.windsurf.test".into(),
                    ..Default::default()
                }),
                activate: false,
                verified_identity: None,
            })
            .unwrap();

        let summary = mgr
            .list(Some(&devin), &std::collections::HashMap::new(), &|_, _| None, true)
            .into_iter()
            .next()
            .unwrap();
        let ns = summary.native_status.as_ref().expect("native_status");
        assert!(ns.logged_in);
        assert_eq!(ns.auth_method.as_deref(), Some("env_api_key"));
        assert_eq!(ns.plan.as_deref(), Some("api-key"));
        assert!(ns.has_local_oauth);
        assert_eq!(ns.matched_account_id.as_deref(), Some(saved_key.id.as_str()));

        // capture(source=None) prefers WINDSURF_API_KEY and preserves WINDSURF_API_SERVER_URL
        let cap_default = mgr
            .capture_with_source(&devin, Some("Default Cap"), None)
            .unwrap();
        assert_eq!(cap_default.auth_kind, AccountAuthKind::ApiKey);
        let stored_cap = mgr.get_stored(&devin, &cap_default.id).unwrap();
        assert_eq!(
            stored_cap.api_config.as_ref().unwrap().base_url,
            "https://ent.windsurf.test"
        );

        // capture(source=Some("oauth")) captures credentials.toml even when env key is set
        let cap_oauth = mgr
            .capture_with_source(&devin, Some("Explicit OAuth"), Some("oauth"))
            .unwrap();
        assert_eq!(cap_oauth.auth_kind, AccountAuthKind::Oauth);
        assert_eq!(cap_oauth.identity.workspace.as_deref(), Some("app.devin.ai"));

        // Corrupt credentials.toml is rejected by validate_login_snapshot on oauth capture
        std::fs::write(&cred_path, "devin_webapp_host = \"https://app.devin.ai\"\n").unwrap();
        assert!(mgr
            .capture_with_source(&devin, None, Some("oauth"))
            .is_err());
    }

    #[test]
    fn parse_auth_status_short_circuits_not_logged_in_and_program_none_skips_negative_cache() {
        let not_logged = "\
Not logged in.

Credentials:
  Credentials path:  /home/user/.local/share/devin/credentials.toml
  Devin webapp:      https://app.devin.ai
";
        assert!(parse_auth_status_output(not_logged).is_none());

        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        let mgr = AccountManager::with_dirs(
            Arc::new(AgentRegistry::new(false)),
            tmp.path().join("base"),
            fake_home.clone(),
        );
        let raw = "windsurf_api_key = \"sk-ws-no-prog-cache-guard-999\"\n";
        let cred = parse_credentials_toml(raw).unwrap();
        let key = credential_account_key(&cred);
        let mut snap = SnapshotBundle::default();
        snap.files.insert(
            CREDENTIALS_SNAPSHOT_KEY.into(),
            base64::engine::general_purpose::STANDARD.encode(raw),
        );
        // Pass an explicit staging home so the non-host guard doesn't fire first; program=None must NOT poison cache.
        on_snapshot_captured(&mgr, &snap, Some(&fake_home), None);
        assert!(
            !DEVIN_STATUS_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&key),
            "program=None must not write a negative cache entry"
        );
    }

    #[test]
    fn corrupt_host_credentials_do_not_clobber_saved_snapshot_or_report_logged_in() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        let mgr = AccountManager::with_dirs(
            Arc::new(AgentRegistry::new(false)),
            tmp.path().join("base"),
            fake_home.clone(),
        );
        mgr.set_test_env(&[]);
        let devin = AgentId::builtin(crate::agents::devin::ID);
        let cred_path = devin_data_dir_for(&fake_home).join("credentials.toml");
        std::fs::create_dir_all(cred_path.parent().unwrap()).unwrap();

        // Capture valid OAuth account A and valid OAuth account B
        std::fs::write(
            &cred_path,
            "windsurf_api_key = \"sk-ws-oauth-account-a\"\ndevin_webapp_host = \"https://a.devin.ai\"\n",
        )
        .unwrap();
        let acc_a = mgr.capture_with_source(&devin, Some("Devin A"), Some("oauth")).unwrap();

        std::fs::write(
            &cred_path,
            "windsurf_api_key = \"sk-ws-oauth-account-b\"\ndevin_webapp_host = \"https://b.devin.ai\"\n",
        )
        .unwrap();
        let acc_b = mgr.capture_with_source(&devin, Some("Devin B"), Some("oauth")).unwrap();

        // Activate A, then corrupt host credentials.toml (file exists but lacks windsurf_api_key)
        mgr.activate(&devin, &acc_a.id).unwrap();
        std::fs::write(&cred_path, "# corrupted credentials without key\n").unwrap();

        // (b) probe_native_status must report logged_in == false and has_local_oauth == false
        let summary_no_env = mgr
            .list(Some(&devin), &std::collections::HashMap::new(), &|_, _| None, true)
            .into_iter()
            .next()
            .unwrap();
        let ns_no_env = summary_no_env.native_status.as_ref().expect("native_status");
        assert!(!ns_no_env.logged_in);
        assert!(!ns_no_env.has_local_oauth);
        assert_eq!(ns_no_env.auth_method, None);
        assert_eq!(ns_no_env.matched_account_id, None);
        assert_eq!(
            ns_no_env.detail_i18n.as_ref().map(|d| d.key.as_str()),
            Some("account.nativeNoCredentials")
        );

        // Even with WINDSURF_API_KEY env var present, corrupt credentials.toml must keep has_local_oauth == false
        mgr.set_test_env(&[("WINDSURF_API_KEY", "sk-ws-env-with-corrupt-file")]);
        let summary_with_env = mgr
            .list(Some(&devin), &std::collections::HashMap::new(), &|_, _| None, true)
            .into_iter()
            .next()
            .unwrap();
        let ns_with_env = summary_with_env.native_status.as_ref().expect("native_status");
        assert!(ns_with_env.logged_in);
        assert_eq!(ns_with_env.auth_method.as_deref(), Some("env_api_key"));
        assert!(!ns_with_env.has_local_oauth);
        mgr.set_test_env(&[]);

        // (a) Switching A -> B -> A must NOT overwrite A's good snapshot with the corrupt host file
        mgr.activate(&devin, &acc_b.id).unwrap();
        mgr.activate(&devin, &acc_a.id).unwrap();
        let restored = std::fs::read_to_string(&cred_path).unwrap();
        let parsed = parse_credentials_toml(&restored).expect("restored A credentials must stay valid");
        assert_eq!(parsed.windsurf_api_key, "sk-ws-oauth-account-a");
    }

    #[test]
    fn parse_credentials_handles_utf8_bom_and_extract_handles_windows_backslashes() {
        let bom_raw = "\u{feff}windsurf_api_key = \"sk-ws-bom-key-123\"\ndevin_webapp_host = \"https://bom.devin.ai\"\n";
        let cred = parse_credentials_toml(bom_raw).expect("UTF-8 BOM credentials must parse");
        assert_eq!(cred.windsurf_api_key, "sk-ws-bom-key-123");
        assert_eq!(cred.devin_webapp_host.as_deref(), Some("https://bom.devin.ai"));

        let mut snap = SnapshotBundle::default();
        snap.files.insert(
            r"AppData\Roaming\devin\credentials.toml".into(),
            base64::engine::general_purpose::STANDARD.encode(bom_raw),
        );
        let ident = parse_host_identity(&snap);
        assert_eq!(ident.account_key, Some(credential_account_key(&cred)));
        assert_eq!(ident.workspace.as_deref(), Some("bom.devin.ai"));
    }
}
