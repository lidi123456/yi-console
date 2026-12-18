//! xAI Grok Build CLI multi-account driver (`GROK_HOME` pure file isolation, OAuth2 device-code
//! & browser login via `auth.json`, and isolated `XAI_API_KEY` + optional base URL).

use crate::accounts::{
    atomic_copy_restricted, find_matching_account, sync_host_skill_links,
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount,
    LoginCommandSpec, LoginTransport, SnapshotBundle, StoredAccount,
};
use crate::agents::common::non_empty_str;
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{
    AccountAuthKind, AccountIdentity, AccountIsolation, AgentAuthSchema, AgentId,
    AgentLoginFlowSpec, ApiKeyConfig, ApiKeyFieldSpec, ApiKeyFormSpec, AppError, LoginDialogKind,
    ToolNativeStatus,
};

pub(crate) const DEFAULT_XAI_API_BASE: &str = "https://api.x.ai/v1";
pub(crate) const DEFAULT_CLI_CHAT_PROXY_BASE: &str = "https://cli-chat-proxy.grok.com/v1";
pub(crate) const DEFAULT_OIDC_ISSUER: &str = "https://auth.x.ai";
pub(crate) const DEFAULT_OIDC_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub(crate) const DEFAULT_OIDC_SCOPE_KEY: &str =
    "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828";
pub(crate) const API_KEY_SCOPE_KEY: &str = "xai::api_key";

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
    AccountDriverCapabilities {
        oauth_isolation: AccountIsolation::Isolated,
        supports_oauth: true,
        supports_api_key: true,
        supports_device_auth: true,
        supports_interactive_login: true,
    }
}

pub(crate) fn auth_schema() -> AgentAuthSchema {
    AgentAuthSchema {
        oauth_label_key: "authOauth".into(),
        api_key_label_key: "authApiKey".into(),
        isolation_chip_key: Some("chipIsolated".into()),
        login_flows: vec![
            AgentLoginFlowSpec {
                id: "device".into(),
                mode: Some("device".into()),
                dialog_kind: LoginDialogKind::Device,
                title_key: "optLoginGrokDevice".into(),
                subtitle_key: Some("optLoginGrokDeviceSub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
            AgentLoginFlowSpec {
                id: "browser".into(),
                mode: Some("browser".into()),
                dialog_kind: LoginDialogKind::Link,
                title_key: "optLoginGrokBrowser".into(),
                subtitle_key: Some("optLoginGrokBrowserSub".into()),
                icon: "globe".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
        ],
        relogin_mode: Some("device".into()),
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("XAI_API_KEY".into()),
                label: None,
                title_key: None,
                placeholder: Some("xai-...".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("GROK_XAI_API_BASE_URL".into()),
                label: None,
                title_key: None,
                placeholder: Some(DEFAULT_XAI_API_BASE.into()),
                advanced: false,
            }),
            model: None,
            auth_token: None,
            supports_provider: false,
            key_only: false,
            hint_key: Some("optApiKeyGrokSub".into()),
            name_title_key: None,
            add_title_key: Some("optApiKeyGrok".into()),
            add_subtitle_key: Some("optApiKeyGrokSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: true,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct GrokAuthEntry {
    pub(crate) file_path: PathBuf,
    pub(crate) scope_key: String,
    pub(crate) key: String,
    pub(crate) auth_mode: String,
    pub(crate) user_id: Option<String>,
    pub(crate) email: Option<String>,
    pub(crate) workspace: Option<String>,
    pub(crate) principal_type: Option<String>,
    pub(crate) principal_id: Option<String>,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_at_ms: Option<i64>,
    pub(crate) oidc_issuer: Option<String>,
    pub(crate) oidc_client_id: Option<String>,
}

impl GrokAuthEntry {
    pub(crate) fn is_oauth(&self) -> bool {
        !self.auth_mode.eq_ignore_ascii_case("api_key") && self.scope_key != API_KEY_SCOPE_KEY
    }

    pub(crate) fn is_legacy_web_login(&self) -> bool {
        self.auth_mode.eq_ignore_ascii_case("web_login")
            || self.scope_key == "https://accounts.x.ai/sign-in"
    }

    pub(crate) fn identity(&self) -> AccountIdentity {
        let account_key = self
            .user_id
            .clone()
            .or_else(|| self.email.clone())
            .or_else(|| self.principal_id.clone());
        AccountIdentity {
            email: self.email.clone(),
            account_key,
            workspace: self.workspace.clone(),
            plan: None,
        }
    }
}

fn parse_expires_at_ms(v: &Value) -> Option<i64> {
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return crate::util::parse_iso(s);
    }
    let n = v
        .as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .filter(|&n| n > 0)?;
    Some(if n > 10_000_000_000 { n } else { n * 1000 })
}

pub(crate) fn parse_auth_json_entries(raw: &str, file_path: PathBuf) -> Vec<GrokAuthEntry> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (scope_key, item) in map {
        let Some(key) = non_empty_str(&item["key"]).map(str::to_string) else {
            continue;
        };
        let auth_mode = non_empty_str(&item["auth_mode"])
            .unwrap_or("oauth")
            .to_string();
        let user_id = non_empty_str(&item["user_id"]).map(str::to_string);
        let email = non_empty_str(&item["email"]).map(str::to_string);
        let workspace = non_empty_str(&item["team_name"])
            .or_else(|| non_empty_str(&item["organization_name"]))
            .map(str::to_string);
        let principal_type = non_empty_str(&item["principal_type"]).map(str::to_string);
        let principal_id = non_empty_str(&item["principal_id"]).map(str::to_string);
        let refresh_token = non_empty_str(&item["refresh_token"]).map(str::to_string);
        let expires_at_ms = parse_expires_at_ms(&item["expires_at"]);
        let (issuer_from_scope, cid_from_scope) = match scope_key.split_once("::") {
            Some((iss, cid)) if iss.starts_with("https://") && !cid.is_empty() => {
                (Some(iss.to_string()), Some(cid.to_string()))
            }
            _ => (None, None),
        };
        let oidc_issuer = non_empty_str(&item["oidc_issuer"])
            .map(str::to_string)
            .or(issuer_from_scope);
        let oidc_client_id = non_empty_str(&item["oidc_client_id"])
            .map(str::to_string)
            .or(cid_from_scope);
        entries.push(GrokAuthEntry {
            file_path: file_path.clone(),
            scope_key,
            key,
            auth_mode,
            user_id,
            email,
            workspace,
            principal_type,
            principal_id,
            refresh_token,
            expires_at_ms,
            oidc_issuer,
            oidc_client_id,
        });
    }
    // Prefer default OIDC scope key, then non-legacy OAuth, then stored API key.
    entries.sort_by_key(|e| {
        if e.scope_key == DEFAULT_OIDC_SCOPE_KEY {
            0
        } else if e.is_oauth() && !e.is_legacy_web_login() {
            1
        } else if e.is_oauth() {
            2
        } else {
            3
        }
    });
    entries
}

/// Read the active non-legacy OAuth entry from an explicit `auth.json` path.
pub(crate) fn read_oauth_credentials_from_path(auth_path: &Path) -> Option<GrokAuthEntry> {
    let raw = std::fs::read_to_string(auth_path).ok()?;
    parse_auth_json_entries(&raw, auth_path.to_path_buf())
        .into_iter()
        .find(|e| e.is_oauth() && !e.is_legacy_web_login())
}

/// Read the active non-legacy OAuth entry from `<grok_home>/auth.json`.
pub(crate) fn read_oauth_credentials(grok_home: &Path) -> Option<GrokAuthEntry> {
    read_oauth_credentials_from_path(&grok_home.join("auth.json"))
}

/// Read a stored static API key entry (`xai::api_key`) from an explicit `auth.json` path.
pub(crate) fn read_stored_api_key_from_path(auth_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(auth_path).ok()?;
    parse_auth_json_entries(&raw, auth_path.to_path_buf())
        .into_iter()
        .find(|e| !e.is_oauth())
        .map(|e| e.key)
}

/// Read a stored static API key entry (`xai::api_key`) from `<grok_home>/auth.json`.
pub(crate) fn read_stored_api_key(grok_home: &Path) -> Option<String> {
    read_stored_api_key_from_path(&grok_home.join("auth.json"))
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &[
        "XAI_API_KEY",
        "GROK_XAI_API_BASE_URL",
        "GROK_CLI_CHAT_PROXY_BASE_URL",
        "GROK_AUTH_PATH",
    ]
}

fn expand_against_home(home: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return home.join(rest);
    }
    crate::paths::expand(trimmed)
}

fn host_grok_home(mgr: &AccountManager) -> PathBuf {
    if let Some(dir) = mgr
        .host_env("GROK_HOME")
        .filter(|s| !s.trim().is_empty())
    {
        return expand_against_home(mgr.home_dir(), &dir);
    }
    mgr.home_dir().join(".grok")
}

fn host_auth_json_path(mgr: &AccountManager) -> PathBuf {
    if let Some(p) = mgr
        .host_env("GROK_AUTH_PATH")
        .filter(|s| !s.trim().is_empty())
    {
        return expand_against_home(mgr.home_dir(), &p);
    }
    host_grok_home(mgr).join("auth.json")
}

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset: Vec<String> = vec![
        "XAI_API_KEY".into(),
        "GROK_XAI_API_BASE_URL".into(),
        "GROK_CLI_CHAT_PROXY_BASE_URL".into(),
        "GROK_AUTH_PATH".into(),
    ];
    let dir = mgr.profile_home(&acc.agent, &acc.id);
    let _ = std::fs::create_dir_all(&dir);
    sync_host_skill_links(&host_grok_home(mgr), &dir);
    env.insert("GROK_HOME".into(), dir.display().to_string());

    if acc.auth_kind == AccountAuthKind::ApiKey {
        if let Some(cfg) = &acc.api_config {
            if !cfg.api_key.trim().is_empty() {
                env.insert("XAI_API_KEY".into(), cfg.api_key.trim().to_string());
            }
            if !cfg.base_url.trim().is_empty() {
                env.insert(
                    "GROK_XAI_API_BASE_URL".into(),
                    cfg.base_url.trim().to_string(),
                );
            }
            for (k, v) in &cfg.extra_env {
                if !k.is_empty() {
                    env.insert(k.clone(), v.clone());
                }
            }
        }
    }

    env_unset.retain(|k| !env.contains_key(k));

    AccountLaunchSpec {
        env,
        env_unset,
        data_dir: Some(dir),
        auth_method: None,
        extra_fingerprint: None,
    }
}

pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    let p = home_dir.join(".grok").join("auth.json");
    if p.is_file() {
        vec![(".grok/auth.json".into(), p)]
    } else {
        vec![]
    }
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    read_oauth_credentials(dir)
        .map(|e| e.identity())
        .unwrap_or_default()
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    use base64::Engine;
    for (rel, b64) in &snap.files {
        if !rel.ends_with("auth.json") {
            continue;
        }
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
            if let Ok(raw) = std::str::from_utf8(&bytes) {
                if let Some(entry) = parse_auth_json_entries(raw, PathBuf::from(rel))
                    .into_iter()
                    .find(|e| e.is_oauth() && !e.is_legacy_web_login())
                {
                    return entry.identity();
                }
            }
        }
    }
    AccountIdentity::default()
}

pub(crate) fn probe_native_status(
    mgr: &AccountManager,
    accounts: &[StoredAccount],
) -> ToolNativeStatus {
    let env_override = mgr.present_env_overrides(native_env_override_vars());
    let auth_path = host_auth_json_path(mgr);
    let env_key = mgr
        .host_env("XAI_API_KEY")
        .filter(|s| !s.trim().is_empty());
    let env_matched_acc = env_key.as_deref().and_then(|k| {
        accounts.iter().find(|a| {
            a.auth_kind == AccountAuthKind::ApiKey
                && a.api_config
                    .as_ref()
                    .is_some_and(|c| c.api_key.trim() == k.trim())
        })
    });
    let env_api_key_matched_id = env_matched_acc.map(|a| a.id.clone());
    let oauth_entry = read_oauth_credentials_from_path(&auth_path);
    let has_local_oauth = oauth_entry.is_some();

    // Grok auth precedence: `auth.json` OAuth takes precedence over `XAI_API_KEY`.
    if let Some(oauth) = oauth_entry {
        let ident = oauth.identity();
        let matched = find_matching_account(accounts, &ident, AccountAuthKind::Oauth);
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("oauth".into()),
            email: oauth.email,
            plan: None,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id,
            has_local_oauth: true,
            detail: None,
            detail_i18n: None,
            actual: None,
        };
    }

    if env_key.is_some() {
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("env_api_key".into()),
            email: env_matched_acc.and_then(|a| a.identity.email.clone()),
            plan: None,
            env_override,
            matched_account_id: env_api_key_matched_id.clone(),
            env_api_key_matched_id,
            has_local_oauth,
            detail: None,
            detail_i18n: None,
            actual: None,
        };
    }

    if let Some(stored_key) = read_stored_api_key_from_path(&auth_path) {
        let matched = accounts
            .iter()
            .find(|a| {
                a.auth_kind == AccountAuthKind::ApiKey
                    && a.api_config
                        .as_ref()
                        .is_some_and(|c| c.api_key.trim() == stored_key.trim())
            })
            .map(|a| a.id.clone());
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("api_key".into()),
            email: None,
            plan: None,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: false,
            detail: None,
            detail_i18n: None,
            actual: None,
        };
    }

    ToolNativeStatus {
        logged_in: false,
        auth_method: None,
        email: None,
        plan: None,
        env_override,
        matched_account_id: None,
        env_api_key_matched_id: None,
        has_local_oauth: false,
        detail: None,
        detail_i18n: None,
        actual: None,
    }
}

pub(crate) fn capture_host(
    mgr: &AccountManager,
    agent: &AgentId,
    new_id: &str,
    source: Option<&str>,
) -> Result<CapturedAccount> {
    let grok_home = host_grok_home(mgr);
    let auth_path = host_auth_json_path(mgr);
    let want_api_key = source == Some("apiKey");
    let want_oauth = source == Some("oauth");

    let env_api_key = mgr
        .host_env("XAI_API_KEY")
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .map(|k| {
            let base = mgr
                .host_env("GROK_XAI_API_BASE_URL")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            (k, base)
        });

    let stored_api_key = || read_stored_api_key_from_path(&auth_path).map(|k| (k, String::new()));

    let build_api_key = |(api_key, base_url): (String, String)| CapturedAccount {
        auth_kind: AccountAuthKind::ApiKey,
        identity: AccountIdentity {
            workspace: (!base_url.is_empty()).then_some(base_url.clone()),
            ..Default::default()
        },
        api_config: Some(ApiKeyConfig {
            api_key,
            base_url,
            ..Default::default()
        }),
        snapshot: None,
        set_active: false,
    };

    if want_api_key {
        if let Some(pair) = env_api_key.or_else(stored_api_key) {
            return Ok(build_api_key(pair));
        }
        bail!(AppError::unauthorized(
            "account.grokNotLoggedIn",
            "No Grok API key found in XAI_API_KEY or ~/.grok/auth.json",
        ));
    }

    if let Some(oauth) = read_oauth_credentials_from_path(&auth_path) {
        let dst = mgr.profile_home(agent, new_id);
        std::fs::create_dir_all(&dst)?;
        atomic_copy_restricted(&oauth.file_path, &dst.join("auth.json"))?;
        let cfg_src = grok_home.join("config.toml");
        if cfg_src.is_file() {
            let _ = atomic_copy_restricted(&cfg_src, &dst.join("config.toml"));
        }
        return Ok(CapturedAccount {
            auth_kind: AccountAuthKind::Oauth,
            identity: oauth.identity(),
            api_config: None,
            snapshot: None,
            set_active: false,
        });
    }

    if !want_oauth {
        if let Some(pair) = env_api_key.or_else(stored_api_key) {
            return Ok(build_api_key(pair));
        }
    }

    bail!(AppError::unauthorized(
        "account.grokNotLoggedIn",
        "Grok is not signed in on this machine; run `grok login --device-auth` or configure XAI_API_KEY",
    ))
}

pub(crate) fn login_command(mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        env_set.push(("GROK_HOME".into(), dir.display().to_string()));
    }
    let (args, transport) = match mode {
        // `grok login --oauth` only enables stdin callback-URL paste (`"Paste the URL here..."`)
        // when `stdin().is_terminal()` is true; PTY ensures both local callback and remote paste work.
        "browser" => (vec!["login".into(), "--oauth".into()], LoginTransport::Pty),
        _ => (
            vec!["login".into(), "--device-auth".into()],
            LoginTransport::Piped,
        ),
    };
    LoginCommandSpec {
        args,
        transport,
        env_set,
        env_unset: vec![
            "XAI_API_KEY".into(),
            "GROK_XAI_API_BASE_URL".into(),
            "GROK_CLI_CHAT_PROXY_BASE_URL".into(),
            "GROK_AUTH_PATH".into(),
        ],
    }
}

pub(crate) fn has_isolated_login_credentials(staging_dir: &Path) -> bool {
    read_oauth_credentials(staging_dir).is_some()
}

pub(crate) fn discover_exportable_profile_files(
    profile_home: &Path,
    auth_kind: AccountAuthKind,
) -> Vec<String> {
    let mut out = Vec::new();
    if auth_kind == AccountAuthKind::Oauth && profile_home.join("auth.json").is_file() {
        out.push("auth.json".to_string());
    }
    if profile_home.join("config.toml").is_file() {
        out.push("config.toml".to_string());
    }
    out
}

fn copy_dir_recursive(src: &Path, dst: &Path, depth: usize) -> Result<bool> {
    if depth > 6 {
        return Ok(false);
    }
    let Ok(rd) = std::fs::read_dir(src) else {
        return Ok(false);
    };
    let mut copied = false;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ft.is_dir() {
            if copy_dir_recursive(&from, &to, depth + 1)? {
                copied = true;
            }
        } else if ft.is_file() {
            if let Some(p) = to.parent() {
                std::fs::create_dir_all(p)?;
            }
            atomic_copy_restricted(&from, &to)?;
            copied = true;
        }
    }
    Ok(copied)
}

pub(crate) fn copy_session_history(
    mgr: &AccountManager,
    from_id: Option<&str>,
    src_file: Option<&Path>,
    to_acc: &StoredAccount,
    external_id: &str,
) -> Result<bool> {
    if !crate::agents::common::is_safe_session_id(external_id) {
        return Ok(false);
    }
    let agent = AgentId::builtin(super::ID);
    let src_dir = match src_file {
        Some(p) => p.parent().map(Path::to_path_buf),
        None => {
            let mut roots: Vec<PathBuf> = match from_id {
                Some(fid) => vec![mgr.profile_home(&agent, fid).join("sessions")],
                None => vec![
                    host_grok_home(mgr).join("sessions"),
                    mgr.home_dir().join(".grok").join("sessions"),
                ],
            };
            roots.dedup();
            roots
                .into_iter()
                .find_map(|r| super::history::find_session_dir_in(&r, external_id))
        }
    };
    let Some(src_dir) = src_dir else {
        return Ok(false);
    };
    let Ok(src_meta) = std::fs::symlink_metadata(&src_dir) else {
        return Ok(false);
    };
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Ok(false);
    }
    if src_dir.file_name().and_then(|s| s.to_str()) != Some(external_id) {
        return Ok(false);
    }
    let Some(cwd_bucket) = src_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
    else {
        return Ok(false);
    };

    let dst_home = mgr.profile_home(&agent, &to_acc.id);
    let dst_dir = dst_home.join("sessions").join(cwd_bucket).join(external_id);
    if src_dir == dst_dir {
        return Ok(true);
    }
    copy_dir_recursive(&src_dir, &dst_dir, 0)
}

pub(crate) fn test_api_key(cfg: &ApiKeyConfig) -> Result<usize> {
    let api_key = cfg.api_key.trim();
    if api_key.is_empty() {
        bail!(AppError::coded(
            yi_proto::error_codes::INVALID_PARAMS,
            "account.apiKeyRequired",
            "API key is required",
        ));
    }
    let base = if cfg.base_url.trim().is_empty() {
        DEFAULT_XAI_API_BASE.to_string()
    } else {
        cfg.base_url.trim().trim_end_matches('/').to_string()
    };
    let url = format!("{base}/models");
    let auth = format!("Bearer {api_key}");
    crate::probe::fetch_models_count(
        &url,
        &[("Authorization", auth.as_str()), ("Accept", "application/json")],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{test_manager, SaveAccountRequest};

    #[test]
    fn grok_isolated_home_resolves_oauth_and_api_key() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_manager(tmp.path().join("yi"), tmp.path().join("home"));
        let id = AgentId::builtin(crate::agents::grok::ID);

        let acc = mgr
            .save(SaveAccountRequest {
                label: Some("xAI API".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "xai-test-key".into(),
                    base_url: "https://api.x.ai/v1".into(),
                    ..Default::default()
                }),
                activate: true,
                ..SaveAccountRequest::for_agent(id.clone())
            })
            .unwrap();

        let resolved = mgr.resolve(&id, Some(&acc.id)).unwrap();
        assert_eq!(
            resolved.env.get("XAI_API_KEY").map(String::as_str),
            Some("xai-test-key")
        );
        assert_eq!(
            resolved.env.get("GROK_XAI_API_BASE_URL").map(String::as_str),
            Some("https://api.x.ai/v1")
        );
        assert!(resolved.env.contains_key("GROK_HOME"));
        assert!(resolved.env_unset.iter().any(|k| k == "GROK_AUTH_PATH"));
    }

    #[test]
    fn parse_auth_json_prefers_default_oidc_over_legacy_and_api_key() {
        let raw = r#"{
            "https://accounts.x.ai/sign-in": {
                "key": "legacy-tok",
                "auth_mode": "web_login",
                "user_id": "u-old",
                "email": "old@example.com"
            },
            "xai::api_key": {
                "key": "xai-key-1",
                "auth_mode": "api_key",
                "user_id": ""
            },
            "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828": {
                "key": "oauth-jwt",
                "auth_mode": "oauth",
                "user_id": "u-123",
                "email": "dev@x.ai",
                "team_name": "Core",
                "refresh_token": "rt-1",
                "expires_at": "2030-01-01T00:00:00Z"
            }
        }"#;
        let entries = parse_auth_json_entries(raw, PathBuf::from("/tmp/auth.json"));
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].scope_key, DEFAULT_OIDC_SCOPE_KEY);
        assert_eq!(entries[0].email.as_deref(), Some("dev@x.ai"));
        assert_eq!(entries[0].workspace.as_deref(), Some("Core"));
        assert!(entries[0].is_oauth());
        assert!(!entries[0].is_legacy_web_login());
    }

    #[test]
    fn login_command_sets_isolated_grok_home_and_clears_overrides() {
        let dir = PathBuf::from("/tmp/staging-grok");
        let dev = login_command("device", Some(&dir));
        assert_eq!(dev.args, vec!["login", "--device-auth"]);
        assert_eq!(dev.transport, LoginTransport::Piped);
        assert!(dev
            .env_set
            .iter()
            .any(|(k, v)| k == "GROK_HOME" && v == "/tmp/staging-grok"));
        assert!(dev.env_unset.iter().any(|k| k == "XAI_API_KEY"));

        let browser = login_command("browser", Some(&dir));
        assert_eq!(browser.args, vec!["login", "--oauth"]);
        assert_eq!(browser.transport, LoginTransport::Pty);

        let schema = auth_schema();
        assert!(schema.api_key_form.unwrap().model.is_none());
        let browser_flow = schema
            .login_flows
            .iter()
            .find(|f| f.id == "browser")
            .unwrap();
        assert!(!browser_flow.local_only);
    }

    #[test]
    fn host_auth_json_path_honors_grok_auth_path_override() {
        let tmp = tempfile::tempdir().unwrap();
        let custom_auth = tmp.path().join("custom-auth.json");
        std::fs::write(
            &custom_auth,
            r#"{
                "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828": {
                    "key": "tok-custom",
                    "auth_mode": "oauth",
                    "user_id": "u-99",
                    "email": "custom@x.ai"
                }
            }"#,
        )
        .unwrap();
        let mgr = test_manager(tmp.path().join("yi"), tmp.path().join("home"));
        let custom_path_str = custom_auth.display().to_string();
        mgr.set_test_env(&[("GROK_AUTH_PATH", custom_path_str.as_str())]);
        let status = probe_native_status(&mgr, &[]);
        assert!(status.logged_in);
        assert_eq!(status.auth_method.as_deref(), Some("oauth"));
        assert_eq!(status.email.as_deref(), Some("custom@x.ai"));

        let id = AgentId::builtin(crate::agents::grok::ID);
        let cap = capture_host(&mgr, &id, "acc-cap", Some("oauth")).unwrap();
        assert_eq!(cap.auth_kind, AccountAuthKind::Oauth);
        assert_eq!(cap.identity.email.as_deref(), Some("custom@x.ai"));
        assert!(mgr.profile_home(&id, "acc-cap").join("auth.json").is_file());
    }
}
