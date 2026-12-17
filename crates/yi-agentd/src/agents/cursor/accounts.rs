//! Cursor-specific multi-account driver helpers (`HostActive` OAuth `auth.json` + Keychain
//! management, macOS file credential store, `cli-config.json` sanitization, `CURSOR_API_KEY`
//! pollution detection & recovery, and isolated `AGENT_CLI_CREDENTIAL_STORE=memory` API-key runs).

use crate::accounts::{
    decode_jwt_claims, find_matching_account, find_matching_api_key, AccountDriverCapabilities,
    AccountLaunchSpec, AccountManager, CapturedAccount, HostLockGuard, LoginCommandSpec,
    LoginTransport, SnapshotBundle, StoredAccount,
};
use crate::agents::AgentAccountDriver;
use anyhow::{bail, Result};
use base64::Engine;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{
    AccountAuthKind, AccountIdentity, AccountIsolation, AccountProfileView,
    AccountState, AgentId, ApiKeyConfig, AppError, ErrorDetail, ToolNativeStatus,
};

/// macOS Cursor processes we start keep their login in files (`AGENT_CLI_CREDENTIAL_STORE=file`), never the Keychain.
pub(crate) fn cursor_file_store() -> bool {
    cfg!(target_os = "macos")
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

pub(crate) fn resolve_launch(acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset = Vec::new();
    match acc.auth_kind {
        AccountAuthKind::Oauth => {
            env_unset.extend(
                ["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"]
                    .into_iter()
                    .map(String::from),
            );
            // macOS: keep the login in files (~/.cursor) rather than the Keychain, so account swaps never write the Keychain.
            if cursor_file_store() {
                env.insert("AGENT_CLI_CREDENTIAL_STORE".into(), "file".into());
            } else {
                env_unset.push("AGENT_CLI_CREDENTIAL_STORE".into());
            }
        }
        AccountAuthKind::ApiKey => {
            // Keep exchanged API-key tokens strictly in process memory so `cursor-agent`
            // neither reads cached host OAuth tokens nor overwrites host `auth.json` / Keychain.
            env.insert("AGENT_CLI_CREDENTIAL_STORE".into(), "memory".into());
            if let Some(cfg) = &acc.api_config {
                if !cfg.api_key.is_empty() {
                    env.insert("CURSOR_API_KEY".into(), cfg.api_key.clone());
                } else {
                    env_unset.push("CURSOR_API_KEY".into());
                }
                if !cfg.auth_token.is_empty() {
                    env.insert("CURSOR_AUTH_TOKEN".into(), cfg.auth_token.clone());
                } else {
                    env_unset.push("CURSOR_AUTH_TOKEN".into());
                }
                if !cfg.base_url.is_empty() {
                    env.insert("CURSOR_API_ENDPOINT".into(), cfg.base_url.clone());
                } else {
                    env_unset.push("CURSOR_API_ENDPOINT".into());
                }
                for (k, v) in &cfg.extra_env {
                    if !k.is_empty() {
                        env.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
    AccountLaunchSpec {
        env,
        env_unset,
        data_dir: None,
        auth_method: None,
        extra_fingerprint: None,
    }
}

fn native_cursor_extra_auth(home: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var("APPDATA")
            .ok()
            .map(|a| PathBuf::from(a).join("Cursor").join("auth.json"))
    } else if !cfg!(target_os = "macos") {
        std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(|x| PathBuf::from(x).join("cursor").join("auth.json"))
            .or_else(|| Some(home.join(".config").join("cursor").join("auth.json")))
    } else {
        None
    }
}

pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut res: Vec<(String, PathBuf)> = [".cursor/auth.json", ".config/cursor/auth.json"]
        .into_iter()
        .map(|rel| (rel.to_string(), home_dir.join(rel)))
        .collect();
    if let Some(p) = native_cursor_extra_auth(home_dir) {
        if let Ok(rel) = p.strip_prefix(home_dir) {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if !res.iter().any(|(r, _)| r == &rel_s) {
                res.push((rel_s, p));
            }
        }
    }
    res
}

pub(crate) fn staging_auth_paths(staging_home: &Path) -> Vec<(String, PathBuf)> {
    let mut paths = host_auth_paths(staging_home);
    for rel in [
        "AppData/Roaming/Cursor/auth.json",
        ".cursor/auth.json",
        ".config/cursor/auth.json",
    ] {
        if !paths.iter().any(|(r, _)| r == rel) {
            paths.push((rel.to_string(), staging_home.join(rel)));
        }
    }
    paths
}

fn cursor_cli_config_paths(home_dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![
        home_dir.join(".cursor/cli-config.json"),
        home_dir.join(".config/cursor/cli-config.json"),
    ];
    if let Ok(custom) = std::env::var("CURSOR_CONFIG_DIR") {
        if !custom.trim().is_empty() {
            out.insert(0, PathBuf::from(custom.trim()).join("cli-config.json"));
        }
    }
    out
}

pub(crate) fn cursor_auth_api_key(bytes: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    v["apiKey"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn cursor_jwt_is_api_key(jwt: &str) -> bool {
    let Some(claims) = decode_jwt_claims(jwt) else {
        return false;
    };
    claims["type"].as_str() == Some("api_key_token") || !claims["apiKeyId"].is_null()
}

pub(crate) fn cursor_bytes_are_api_key(bytes: &[u8]) -> bool {
    if cursor_auth_api_key(bytes).is_some() {
        return true;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    v["accessToken"].as_str().is_some_and(cursor_jwt_is_api_key)
        || v["refreshToken"].as_str().is_some_and(cursor_jwt_is_api_key)
}

fn cursor_snapshot_api_key(snap: &SnapshotBundle) -> Option<String> {
    if let Some(k) = snap
        .decode_file("auth.json")
        .and_then(|bytes| cursor_auth_api_key(&bytes))
    {
        return Some(k);
    }
    snap.keyring
        .iter()
        .find(|e| e.service.eq_ignore_ascii_case("cursor-api-key"))
        .and_then(|e| String::from_utf8(e.secret_bytes()).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn cursor_snapshot_is_api_key(snap: &SnapshotBundle) -> bool {
    if cursor_snapshot_api_key(snap).is_some() {
        return true;
    }
    for (k, b64) in &snap.files {
        if k.ends_with("auth.json") {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                if cursor_bytes_are_api_key(&bytes) {
                    return true;
                }
            }
        }
    }
    snap.keyring.iter().any(|e| {
        (e.service.contains("cursor-access-token") || e.service.contains("cursor-refresh-token"))
            && cursor_jwt_is_api_key(e.secret.trim())
    })
}

fn cursor_snapshot_sub(snap: &SnapshotBundle) -> Option<String> {
    if let Some(sub) = snap
        .decode_file("auth.json")
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|v| {
            v["accessToken"]
                .as_str()
                .and_then(decode_jwt_claims)
                .and_then(|c| c["sub"].as_str().filter(|s| !s.is_empty()).map(String::from))
        })
    {
        return Some(sub);
    }
    snap.keyring
        .iter()
        .find(|e| e.service.contains("cursor-access-token"))
        .and_then(|e| decode_jwt_claims(e.secret.trim()))
        .and_then(|c| c["sub"].as_str().filter(|s| !s.is_empty()).map(String::from))
}

/// Clear stale `authInfo` (such as `activeTeamId`) and `privacyCache` from Cursor's `cli-config.json`
/// when switching to an empty or different Cursor OAuth account, preserving user editor/model settings.
pub(crate) fn sanitize_cursor_cli_config(home_dir: &Path, snap: &SnapshotBundle) {
    let target_sub = cursor_snapshot_sub(snap);
    for cfg_path in cursor_cli_config_paths(home_dir) {
        let Ok(raw) = std::fs::read_to_string(&cfg_path) else {
            continue;
        };
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(obj) = v.as_object_mut() else {
            continue;
        };
        let cur_sub = obj
            .get("authInfo")
            .and_then(|a| a.get("authId"))
            .and_then(|s| s.as_str());
        let should_clear = snap.is_empty()
            || match (cur_sub, target_sub.as_deref()) {
                (Some(c), Some(t)) => c != t,
                (Some(_), None) => true,
                _ => false,
            };
        if should_clear {
            let mut modified = false;
            if obj.remove("authInfo").is_some() {
                modified = true;
            }
            if obj.remove("privacyCache").is_some() {
                modified = true;
            }
            if modified {
                if let Ok(updated) = serde_json::to_string_pretty(&v) {
                    let _ = std::fs::write(&cfg_path, updated);
                }
            }
        }
    }
}

/// Load Cursor's saved OAuth `auth.json` bytes if the snapshot exists and wasn't polluted with `apiKey`.
pub(crate) fn load_cursor_oauth_auth_bytes(
    mgr: &AccountManager,
    account_id: &str,
) -> Option<Vec<u8>> {
    let cursor = AgentId::builtin(crate::agents::cursor::ID);
    let snap = mgr.load_snapshot(&cursor, account_id)?;
    if cursor_snapshot_is_api_key(&snap) {
        return None;
    }
    let bytes = snap.decode_file("auth.json")?;
    if cursor_bytes_are_api_key(&bytes) {
        return None;
    }
    Some(bytes)
}

pub(crate) fn has_clean_cursor_oauth_snapshot(mgr: &AccountManager, account_id: &str) -> bool {
    let cursor = AgentId::builtin(crate::agents::cursor::ID);
    mgr.load_snapshot(&cursor, account_id)
        .is_some_and(|s| !s.is_empty() && !cursor_snapshot_is_api_key(&s))
}

/// Ensure host Cursor credentials match the saved clean OAuth snapshot for `account_id`,
/// recovering automatically if an external `CURSOR_API_KEY` process polluted `auth.json` or Keychain,
/// and rejecting snapshots that are themselves API-key credentials.
pub(crate) fn ensure_cursor_oauth_host_clean(
    mgr: &AccountManager,
    account_id: &str,
) -> Result<()> {
    let cursor = AgentId::builtin(crate::agents::cursor::ID);
    let Some(driver) = mgr.driver(&cursor) else {
        return Ok(());
    };
    mgr.with_host_lock(|host| {
        let Some(clean) = mgr.load_snapshot(&cursor, account_id) else {
            bail!(AppError::unauthorized(
                "account.cursorMissingSnapshot",
                "This Cursor OAuth account is missing its login snapshot; click Re-login in Account Manager to authorize via browser",
            ));
        };
        if clean.is_empty() || cursor_snapshot_is_api_key(&clean) {
            bail!(AppError::unauthorized(
                "account.cursorCredentialsAreApiKey",
                "Saved credentials for this Cursor OAuth account are an API key instead of a web OAuth login; click Re-login in Account Manager to authorize",
            ));
        }
        let Ok(cur) = host.take_snapshot(driver) else {
            return Ok(());
        };
        if cur.is_empty() || cursor_snapshot_is_api_key(&cur) {
            host.restore_snapshot(&cursor, driver, &clean)?;
        }
        Ok(())
    })
}

pub(crate) fn validate_host_snapshot_for_activate(snap: &SnapshotBundle) -> Result<()> {
    if cursor_snapshot_is_api_key(snap) {
        bail!(AppError::unauthorized(
            "account.cursorCredentialsAreApiKey",
            "Saved credentials for this Cursor OAuth account are an API key instead of a web OAuth login; click Re-login in Account Manager to authorize",
        ));
    }
    Ok(())
}

pub(crate) fn validate_login_snapshot(snap: &SnapshotBundle) -> Result<()> {
    if cursor_snapshot_is_api_key(snap) {
        bail!(AppError::unauthorized(
            "account.loginNoWebOauthCredentials",
            "Login process did not produce web OAuth credentials; please try again",
        ));
    }
    Ok(())
}

pub(crate) fn enrich_view(
    mgr: &AccountManager,
    acc: &StoredAccount,
    view: &mut AccountProfileView,
) {
    if acc.auth_kind == AccountAuthKind::Oauth
        && view.state == AccountState::Ready
        && !has_clean_cursor_oauth_snapshot(mgr, &acc.id)
    {
        view.state = AccountState::NeedsLogin;
        view.state_detail = Some(
            "Saved credentials are a CURSOR_API_KEY instead of a web OAuth login; click Re-login to authorize"
                .into(),
        );
        view.state_i18n = Some(ErrorDetail::new("account.cursorSavedApiKeyInsteadOfOauth"));
    }
}

pub(crate) fn parse_host_identity(mgr: &AccountManager, snap: &SnapshotBundle) -> AccountIdentity {
    let mut email: Option<String> = None;
    let mut sub: Option<String> = None;
    if let Some(bytes) = snap.decode_file("auth.json") {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            email = v["email"]
                .as_str()
                .or_else(|| v["user"]["email"].as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
            if let Some(claims) = v["accessToken"].as_str().and_then(decode_jwt_claims) {
                if email.is_none() {
                    email = claims["email"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                }
                sub = claims["sub"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from);
            }
        }
    }
    if sub.is_none() {
        for e in &snap.keyring {
            if e.service.contains("cursor-access-token") {
                if let Some(claims) = decode_jwt_claims(e.secret.trim()) {
                    if email.is_none() {
                        email = claims["email"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(String::from);
                    }
                    sub = claims["sub"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    break;
                }
            }
        }
    }
    let mut workspace: Option<String> = None;
    for cfg_path in cursor_cli_config_paths(mgr.home_dir()) {
        let Ok(raw) = std::fs::read_to_string(&cfg_path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let ai = &v["authInfo"];
        if !ai.is_object() {
            continue;
        }
        let cfg_sub = ai["authId"].as_str().filter(|s| !s.is_empty());
        if let (Some(s), Some(cs)) = (sub.as_deref(), cfg_sub) {
            if s != cs {
                continue;
            }
        }
        if email.is_none() {
            email = ai["email"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from);
        }
        if workspace.is_none() {
            workspace = ai["teamName"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from);
        }
        if sub.is_none() {
            sub = cfg_sub.map(String::from);
        }
        break;
    }
    AccountIdentity {
        account_key: sub.or_else(|| email.clone()),
        email,
        workspace,
        ..Default::default()
    }
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"]
}

/// On macOS, Yi Console runs Cursor with `AGENT_CLI_CREDENTIAL_STORE=file` so account switches never
/// touch Keychain; however a user who signed in natively via `cursor-agent login` in their terminal has
/// credentials in macOS Keychain (`cursor-access-token`). Merge Keychain entries read-only when file
/// auth is absent so native status detection and host capture still see that login.
#[cfg(target_os = "macos")]
fn with_macos_keychain_fallback(mut snap: SnapshotBundle) -> SnapshotBundle {
    if snap.is_empty() {
        if let Ok(kr) = crate::keyring::snapshot(&super::KEYRING_SPEC) {
            if !kr.is_empty() {
                snap.keyring = kr;
            }
        }
    }
    snap
}

#[cfg(not(target_os = "macos"))]
fn with_macos_keychain_fallback(snap: SnapshotBundle) -> SnapshotBundle {
    snap
}

/// Convert a macOS Keychain-only Cursor snapshot into a `.cursor/auth.json` file snapshot so the
/// captured account works cleanly under `AGENT_CLI_CREDENTIAL_STORE=file` and passes
/// `validate_host_snapshot_entries` (which rejects non-empty `snap.keyring` when `keyring_spec()` is `None`).
/// Returns `true` when `.cursor/auth.json` was materialized from Keychain entries.
#[cfg(any(target_os = "macos", test))]
fn materialize_keychain_cursor_auth_json(snap: &mut SnapshotBundle) -> bool {
    use base64::Engine;
    if !snap.files.is_empty() || snap.keyring.is_empty() {
        return false;
    }
    let mut access = None::<String>;
    let mut refresh = None::<String>;
    for e in &snap.keyring {
        let secret = e.secret.trim();
        if secret.is_empty() {
            continue;
        }
        if e.service.contains("cursor-refresh-token") {
            refresh = Some(secret.to_string());
        } else if e.service.contains("cursor-access-token") || e.service.eq_ignore_ascii_case("cursor") {
            access = Some(secret.to_string());
        }
    }
    // Always clear keyring entries on macOS file-store mode so `validate_host_snapshot_entries`
    // never fails with `account.snapshotInvalidKeyring`.
    snap.keyring.clear();
    let Some(access_token) = access else {
        return false;
    };
    let mut obj = serde_json::json!({ "accessToken": access_token });
    if let Some(rt) = refresh {
        obj["refreshToken"] = serde_json::json!(rt);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&obj) {
        snap.files.insert(
            ".cursor/auth.json".to_string(),
            base64::engine::general_purpose::STANDARD.encode(bytes),
        );
        return true;
    }
    false
}

pub(crate) fn probe_native_status(
    mgr: &AccountManager,
    driver: &dyn AgentAccountDriver,
    accounts: &[StoredAccount],
    active_id: Option<&str>,
) -> ToolNativeStatus {
    let env_override = mgr.present_env_overrides(native_env_override_vars());
    let env_key = mgr.host_env("CURSOR_API_KEY");
    let snap = with_macos_keychain_fallback(
        mgr.with_host_lock(|host| host.take_snapshot(driver))
            .unwrap_or_default(),
    );
    let file_api_key = cursor_snapshot_api_key(&snap);
    let is_api_key_snap = cursor_snapshot_is_api_key(&snap);
    let has_local_oauth = !snap.is_empty() && !is_api_key_snap;

    if let Some(key) = env_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let matched = find_matching_api_key(accounts, key);
        let matched_acc = matched
            .as_deref()
            .and_then(|id| accounts.iter().find(|a| a.id == id));
        let file_ident = if file_api_key.as_deref() == Some(key) {
            parse_host_identity(mgr, &snap)
        } else {
            AccountIdentity::default()
        };
        let email = matched_acc
            .and_then(|a| a.identity.email.clone())
            .or(file_ident.email);
        let plan = matched_acc
            .and_then(|a| a.identity.plan.clone())
            .or(file_ident.plan);
        let (detail, detail_i18n) = if has_local_oauth {
            (
                Some("Host environment variable CURSOR_API_KEY overrides local OAuth login; it is automatically masked when switching to an OAuth account".into()),
                Some(ErrorDetail::new("account.nativeCursorEnvOverridesOauth")),
            )
        } else {
            (
                Some("Using host environment variable CURSOR_API_KEY; it is automatically masked when switching to an OAuth account".into()),
                Some(ErrorDetail::new("account.nativeCursorEnvApiKey")),
            )
        };
        ToolNativeStatus {
            logged_in: true,
            actual: None,
            auth_method: Some("env_api_key".into()),
            email,
            plan,
            env_override,
            matched_account_id: matched.clone(),
            env_api_key_matched_id: matched,
            has_local_oauth,
            detail,
            detail_i18n,
        }
    } else if is_api_key_snap {
        let ident = parse_host_identity(mgr, &snap);
        let matched = file_api_key
            .as_deref()
            .and_then(|key| find_matching_api_key(accounts, key))
            .or_else(|| find_matching_account(accounts, &ident, AccountAuthKind::ApiKey));
        ToolNativeStatus {
            logged_in: true,
            actual: None,
            auth_method: Some("api_key".into()),
            email: ident.email,
            plan: ident.plan,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: false,
            detail: Some("auth.json stores CURSOR_API_KEY credentials".into()),
            detail_i18n: Some(ErrorDetail::new("account.nativeCursorAuthFileApiKey")),
        }
    } else if !snap.is_empty() {
        let ident = parse_host_identity(mgr, &snap);
        let matched = find_matching_account(accounts, &ident, AccountAuthKind::Oauth).or_else(
            || {
                active_id
                    .and_then(|id| accounts.iter().find(|a| a.id == id))
                    .filter(|a| a.auth_kind == AccountAuthKind::Oauth)
                    .map(|a| a.id.clone())
            },
        );
        ToolNativeStatus {
            logged_in: true,
            actual: None,
            auth_method: Some("oauth".into()),
            email: ident.email,
            plan: ident.plan,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: true,
            detail: None,
            detail_i18n: None,
        }
    } else {
        ToolNativeStatus {
            logged_in: false,
            actual: None,
            auth_method: None,
            email: None,
            plan: None,
            env_override,
            matched_account_id: None,
            env_api_key_matched_id: None,
            has_local_oauth: false,
            detail: Some("No system Cursor login credentials or CURSOR_API_KEY detected".into()),
            detail_i18n: Some(ErrorDetail::new("account.nativeNoCursorCredentials")),
        }
    }
}

pub(crate) fn capture_host(
    mgr: &AccountManager,
    host: &HostLockGuard<'_>,
    agent: &AgentId,
    driver: &dyn AgentAccountDriver,
    source: Option<&str>,
) -> Result<CapturedAccount> {
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut snap = with_macos_keychain_fallback(host.take_snapshot(driver).unwrap_or_default());
    // Inspect API key & pollution BEFORE materializing/clearing Keychain entries on macOS,
    // so Keychain-only `cursor-api-key` logins are captured and mixed Keychain state is flagged.
    let file_api_key = cursor_snapshot_api_key(&snap);
    let is_polluted = cursor_snapshot_is_api_key(&snap);
    #[cfg(target_os = "macos")]
    let materialized_from_keychain = materialize_keychain_cursor_auth_json(&mut snap);
    #[cfg(not(target_os = "macos"))]
    let materialized_from_keychain = false;
    let env_key = mgr.host_env("CURSOR_API_KEY");
    match source {
        Some("oauth") => {
            if snap.is_empty() || is_polluted {
                bail!(AppError::unauthorized(
                    "account.cursorNoWebOauthFound",
                    "No Cursor web OAuth credentials found on this host (local credentials are CURSOR_API_KEY); click OAuth / CLI Login to authorize",
                ));
            }
            if materialized_from_keychain {
                // Persist `.cursor/auth.json` to disk immediately so the first launch under
                // `AGENT_CLI_CREDENTIAL_STORE=file` finds the captured OAuth token.
                host.restore_snapshot(agent, driver, &snap)?;
            }
            let identity = parse_host_identity(mgr, &snap);
            Ok(CapturedAccount {
                auth_kind: AccountAuthKind::Oauth,
                identity,
                api_config: None,
                snapshot: Some(snap),
                set_active: true,
            })
        }
        Some("apiKey") => {
            let Some(key) = env_key.or_else(|| file_api_key.clone()) else {
                bail!(AppError::unauthorized(
                    "account.cursorNoApiKeyFound",
                    "No CURSOR_API_KEY environment variable or API key credentials found on this host",
                ));
            };
            let identity = if file_api_key.as_deref() == Some(key.as_str()) {
                parse_host_identity(mgr, &snap)
            } else {
                AccountIdentity::default()
            };
            Ok(CapturedAccount {
                auth_kind: AccountAuthKind::ApiKey,
                identity,
                api_config: Some(ApiKeyConfig {
                    api_key: key,
                    ..Default::default()
                }),
                snapshot: None,
                set_active: false,
            })
        }
        _ => {
            if let Some(key) = env_key.or_else(|| file_api_key.clone()) {
                let identity = if file_api_key.as_deref() == Some(key.as_str()) {
                    parse_host_identity(mgr, &snap)
                } else {
                    AccountIdentity::default()
                };
                Ok(CapturedAccount {
                    auth_kind: AccountAuthKind::ApiKey,
                    identity,
                    api_config: Some(ApiKeyConfig {
                        api_key: key,
                        ..Default::default()
                    }),
                    snapshot: None,
                    set_active: false,
                })
            } else if snap.is_empty() {
                bail!(AppError::unauthorized(
                    "account.noSavedOauthCredentials",
                    "No saved OAuth login credentials found for cursor on this host",
                )
                .param("tool", agent.as_str())
                .param("agent", agent.as_str()));
            } else if is_polluted {
                bail!(AppError::unauthorized(
                    "account.cursorNoWebOauthFound",
                    "No Cursor web OAuth credentials found on this host (local credentials are CURSOR_API_KEY); click OAuth / CLI Login to authorize",
                ));
            } else {
                if materialized_from_keychain {
                    host.restore_snapshot(agent, driver, &snap)?;
                }
                let identity = parse_host_identity(mgr, &snap);
                Ok(CapturedAccount {
                    auth_kind: AccountAuthKind::Oauth,
                    identity,
                    api_config: None,
                    snapshot: Some(snap),
                    set_active: true,
                })
            }
        }
    }
}

pub(crate) fn login_command() -> LoginCommandSpec {
    LoginCommandSpec {
        args: vec!["login".into()],
        transport: LoginTransport::Piped,
        env_set: vec![
            ("NO_OPEN_BROWSER".into(), "1".into()),
            // Files under the login home, never the system keychain.
            ("AGENT_CLI_CREDENTIAL_STORE".into(), "file".into()),
        ],
        env_unset: vec![
            "CURSOR_API_KEY".into(),
            "CURSOR_AUTH_TOKEN".into(),
            "CURSOR_CONFIG_DIR".into(),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{test_manager, SaveAccountRequest};

    fn temp_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("yi");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        (tmp, base, home)
    }

    #[test]
    fn cursor_env_api_key_takes_precedence_over_oauth_and_protects_snapshot() {
        let (_t, base, home) = temp_dirs();
        let cursor_dir = home.join(".config/cursor");
        let dot_cursor = home.join(".cursor");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        std::fs::create_dir_all(&dot_cursor).unwrap();

        let oauth_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"sub":"auth0|user_oauth_1","type":"session"}"#);
        let oauth_jwt = format!("eyJhbGciOiJub25lIn0.{oauth_payload}.sig");
        let oauth_json = serde_json::json!({
            "accessToken": oauth_jwt,
            "refreshToken": oauth_jwt,
        })
        .to_string();
        std::fs::write(cursor_dir.join("auth.json"), &oauth_json).unwrap();
        std::fs::write(
            dot_cursor.join("cli-config.json"),
            r#"{"authInfo":{"email":"oauth@example.com","authId":"auth0|user_oauth_1","teamName":"Acme","activeTeamId":42},"editor":{"vimMode":true}}"#,
        )
        .unwrap();

        let mgr = test_manager(base, home);
        let cursor = AgentId::builtin(crate::agents::cursor::ID);
        mgr.set_test_env(&[]);
        let oauth_acc = mgr.capture_with_source(&cursor, None, None).unwrap();
        assert_eq!(oauth_acc.auth_kind, AccountAuthKind::Oauth);
        assert_eq!(oauth_acc.label, "oauth@example.com");
        assert_eq!(
            oauth_acc.identity.account_key.as_deref(),
            Some("auth0|user_oauth_1")
        );
        assert_eq!(oauth_acc.identity.workspace.as_deref(), Some("Acme"));

        // When CURSOR_API_KEY is set, native status prioritizes env_api_key over OAuth while reporting has_local_oauth.
        mgr.set_test_env(&[("CURSOR_API_KEY", "key_env_123")]);
        let stored_before = mgr.all_accounts_for_agent(&cursor);
        let st_unmatched = mgr.probe_native_status(&cursor, &stored_before, Some(&oauth_acc.id));
        assert!(st_unmatched.logged_in);
        assert_eq!(st_unmatched.auth_method.as_deref(), Some("env_api_key"));
        assert_eq!(st_unmatched.matched_account_id, None);
        assert_eq!(st_unmatched.env_api_key_matched_id, None);
        assert!(st_unmatched.has_local_oauth);
        assert_eq!(st_unmatched.env_override.as_deref(), Some("CURSOR_API_KEY"));

        // Capture with source="oauth" still captures local OAuth even when CURSOR_API_KEY is set!
        let oauth_acc_2 = mgr
            .capture_with_source(&cursor, None, Some("oauth"))
            .unwrap();
        assert_eq!(oauth_acc_2.auth_kind, AccountAuthKind::Oauth);
        assert_eq!(oauth_acc_2.label, "oauth@example.com #2");

        // Save an isolated ApiKey profile with memory credential store.
        let key_acc = mgr
            .save(SaveAccountRequest {
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "key_env_123".into(),
                    base_url: "https://api2.cursor.example".into(),
                    ..Default::default()
                }),
                verified_identity: Some(AccountIdentity {
                    email: Some("oauth@example.com".into()),
                    plan: Some("Team".into()),
                    account_key: Some("oauth@example.com".into()),
                    workspace: None,
                }),
                ..SaveAccountRequest::for_agent(cursor.clone())
            })
            .unwrap();
        assert_eq!(key_acc.auth_kind, AccountAuthKind::ApiKey);
        assert_eq!(key_acc.isolation, AccountIsolation::Isolated);
        assert_eq!(key_acc.label, "oauth@example.com (API Key)");
        let resolved_key = mgr.resolve(&cursor, Some(&key_acc.id)).unwrap();
        assert_eq!(resolved_key.env.get("CURSOR_API_KEY").unwrap(), "key_env_123");
        assert_eq!(
            resolved_key.env.get("AGENT_CLI_CREDENTIAL_STORE").unwrap(),
            "memory"
        );
        assert_eq!(
            resolved_key.env.get("CURSOR_API_ENDPOINT").unwrap(),
            "https://api2.cursor.example"
        );
        let resolved_oauth = mgr.resolve(&cursor, Some(&oauth_acc.id)).unwrap();
        assert!(resolved_oauth.env_unset.contains(&"CURSOR_API_KEY".to_string()));
        assert!(resolved_oauth
            .env_unset
            .contains(&"CURSOR_AUTH_TOKEN".to_string()));
        if cursor_file_store() {
            assert_eq!(
                resolved_oauth.env.get("AGENT_CLI_CREDENTIAL_STORE").map(String::as_str),
                Some("file")
            );
        } else {
            assert!(resolved_oauth
                .env_unset
                .contains(&"AGENT_CLI_CREDENTIAL_STORE".to_string()));
        }

        // Native status now matches the ApiKey profile, not the OAuth profile.
        let stored_after = mgr.all_accounts_for_agent(&cursor);
        let st_matched = mgr.probe_native_status(&cursor, &stored_after, Some(&oauth_acc.id));
        assert_eq!(
            st_matched.matched_account_id.as_deref(),
            Some(key_acc.id.as_str())
        );
        assert_eq!(
            st_matched.env_api_key_matched_id.as_deref(),
            Some(key_acc.id.as_str())
        );

        // If an external CURSOR_API_KEY run pollutes auth.json (including JWT type=api_key_token), ensure_cursor_oauth_host_clean recovers OAuth.
        mgr.set_test_env(&[]);
        let key_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"sub":"auth0|other_user","type":"api_key_token","apiKeyId":"999"}"#);
        let key_jwt = format!("eyJhbGciOiJub25lIn0.{key_payload}.sig");
        std::fs::write(
            cursor_dir.join("auth.json"),
            serde_json::json!({ "accessToken": key_jwt, "refreshToken": key_jwt }).to_string(),
        )
        .unwrap();
        assert!(mgr.capture_with_source(&cursor, None, Some("oauth")).is_err());
        ensure_cursor_oauth_host_clean(&mgr, &oauth_acc.id).unwrap();
        let restored = std::fs::read_to_string(cursor_dir.join("auth.json")).unwrap();
        assert!(restored.contains(&oauth_jwt));
        assert!(!restored.contains(&key_jwt));
    }

    #[test]
    fn materialize_keychain_cursor_auth_json_creates_auth_file_entry_and_passes_file_store_validation() {
        struct FileStoreOnlyCursorDriver;
        impl AgentAccountDriver for FileStoreOnlyCursorDriver {
            fn oauth_isolation(&self) -> AccountIsolation {
                AccountIsolation::HostActive
            }
            fn driver_capabilities(&self) -> AccountDriverCapabilities {
                driver_capabilities()
            }
            fn keyring_spec(&self) -> Option<&'static crate::keyring::KeyringSpec> {
                None
            }
            fn auth_schema(&self) -> yi_proto::AgentAuthSchema {
                yi_proto::AgentAuthSchema::default()
            }
            fn resolve_launch(&self, _mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
                resolve_launch(acc)
            }
            fn host_auth_paths(&self, home_dir: &Path) -> Vec<(String, PathBuf)> {
                host_auth_paths(home_dir)
            }
            fn staging_auth_paths(&self, staging_home: &Path) -> Vec<(String, PathBuf)> {
                staging_auth_paths(staging_home)
            }
        }

        let (_t, _base, home) = temp_dirs();
        let driver = FileStoreOnlyCursorDriver;
        let mut snap = SnapshotBundle::default();
        snap.keyring.push(crate::keyring::KeyringEntry::from_bytes(
            "cursor-access-token".into(),
            "cursor-user".into(),
            None,
            b"tok_access_123",
        ));
        snap.keyring.push(crate::keyring::KeyringEntry::from_bytes(
            "cursor-refresh-token".into(),
            "cursor-user".into(),
            None,
            b"tok_refresh_456",
        ));

        // Before materializing, a file-store-only driver rejects non-empty `snap.keyring`.
        assert!(
            crate::accounts::validate_host_snapshot_entries_for_test(&driver, &home, &snap).is_err()
        );

        assert!(materialize_keychain_cursor_auth_json(&mut snap));
        assert!(
            snap.keyring.is_empty(),
            "snap.keyring must be cleared after materializing .cursor/auth.json"
        );
        // After materializing, `validate_host_snapshot_entries` passes cleanly.
        crate::accounts::validate_host_snapshot_entries_for_test(&driver, &home, &snap).unwrap();

        let b64 = snap
            .files
            .get(".cursor/auth.json")
            .expect("auth.json materialized from keychain");
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["accessToken"], "tok_access_123");
        assert_eq!(parsed["refreshToken"], "tok_refresh_456");

        // Keychain-only cursor-api-key (and mixed cursor-api-key + cursor-access-token) must be
        // detected before `materialize_keychain_cursor_auth_json` clears `snap.keyring`.
        let mut api_only = SnapshotBundle::default();
        api_only.keyring.push(crate::keyring::KeyringEntry::from_bytes(
            "cursor-api-key".into(),
            "cursor-user".into(),
            None,
            b"key_from_keychain_999",
        ));
        assert_eq!(cursor_snapshot_api_key(&api_only).as_deref(), Some("key_from_keychain_999"));
        assert!(cursor_snapshot_is_api_key(&api_only));
        assert!(!materialize_keychain_cursor_auth_json(&mut api_only));
        assert!(api_only.keyring.is_empty());
        assert!(api_only.files.is_empty());
    }
}
