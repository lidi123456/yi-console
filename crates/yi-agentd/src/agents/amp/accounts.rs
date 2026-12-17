//! Amp CLI multi-account driver (`HostActive` OAuth snapshots covering OS keyring +
//! `~/.local/share/amp/{secrets,accounts}.json`, plus isolated `AMP_API_KEY` + `AMP_URL` profiles).

use crate::accounts::{
    find_matching_api_key, sync_host_skill_links, AccountDriverCapabilities, AccountLaunchSpec,
    AccountManager, CapturedAccount, HostLockGuard, LoginCommandSpec, LoginTransport,
    SnapshotBundle, StoredAccount,
};
use crate::agents::common::non_empty_str;
use crate::agents::AgentAccountDriver;
use anyhow::{bail, Result};
use base64::Engine;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{
    error_codes, AccountAuthKind, AccountIdentity, AccountIsolation, AgentAuthSchema, AgentId,
    AgentLoginFlowSpec, ApiKeyConfig, ApiKeyFieldSpec, ApiKeyFormSpec, AppError, LoginDialogKind,
    ToolNativeStatus,
};

/// Scoped strictly to Amp CLI's real keyring prefix (`amp.cli.*`) so macOS Apple system
/// services (`com.apple.amp.*`) are never matched.
pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["amp.cli", "sourcegraph-amp", "sourcegraph.amp"],
    known_pairs: &[
        ("amp.cli.account", ""),
        ("amp.cli.account", "default"),
        ("amp.cli.account", "amp"),
    ],
    scoped_services: &[],
};

/// Amp CLI ignores `XDG_DATA_HOME` on macOS and Windows and always uses `~/.local/share/amp`.
/// Per XDG Base Directory spec, relative `XDG_DATA_HOME` paths are ignored.
pub(crate) fn amp_data_dir_for(home_dir: &Path) -> PathBuf {
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if home_dir == crate::paths::home() {
            if let Some(xdg) = crate::tools::host_env_var("XDG_DATA_HOME") {
                let p = PathBuf::from(xdg.trim());
                if p.is_absolute() {
                    return p.join("amp");
                }
            }
        }
    }
    home_dir.join(".local").join("share").join("amp")
}

pub(crate) fn amp_config_dir_for(home_dir: &Path) -> PathBuf {
    if home_dir == crate::paths::home() {
        if let Some(xdg) = crate::tools::host_env_var("XDG_CONFIG_HOME") {
            let p = PathBuf::from(xdg.trim());
            if p.is_absolute() {
                return p.join("amp");
            }
        }
    }
    home_dir.join(".config").join("amp")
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
        // HostActive OAuth uses AccountManager's standard HostActive indicator.
        isolation_chip_key: None,
        login_flows: vec![AgentLoginFlowSpec {
            id: "browser".into(),
            mode: Some("browser".into()),
            dialog_kind: LoginDialogKind::Link,
            title_key: "optLoginAmpBrowser".into(),
            subtitle_key: Some("optLoginAmpBrowserSub".into()),
            icon: "globe".into(),
            local_only: false,
            terminal_command: None,
            terminal_title_key: None,
            terminal_step_key: None,
            terminal_note_key: None,
        }],
        relogin_mode: Some("browser".into()),
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("AMP_API_KEY".into()),
                label: None,
                title_key: None,
                placeholder: Some("sgamp_user_...".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("AMP_URL".into()),
                label: None,
                title_key: None,
                placeholder: Some("https://ampcode.com".into()),
                advanced: true,
            }),
            model: None,
            auth_token: None,
            supports_provider: false,
            key_only: false,
            hint_key: Some("optApiKeyAmpSub".into()),
            name_title_key: None,
            add_title_key: Some("optApiKeyAmp".into()),
            add_subtitle_key: Some("optApiKeyAmpSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

/// Canonical logical credential keys snapshotted for `HostActive` OAuth switching, mapped to the
/// host's real Amp data directory (`write_host_snapshot_unlocked` resolves targets via this map,
/// keeping snapshot keys portable across custom `XDG_DATA_HOME`, login staging, and cross-host imports).
/// Intentionally excludes user `settings.json` so unauthenticated machines are never reported
/// as logged in and user settings are never overwritten across account switches.
pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    let data = amp_data_dir_for(home_dir);
    vec![
        (
            ".local/share/amp/secrets.json".into(),
            data.join("secrets.json"),
        ),
        (
            ".local/share/amp/accounts.json".into(),
            data.join("accounts.json"),
        ),
    ]
}

fn parse_amp_identity_json(raw: &str) -> AccountIdentity {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return AccountIdentity::default();
    };
    let mut id = AccountIdentity::default();
    let candidate = if let Some(arr) = v.as_array() {
        arr.iter()
            .find(|a| a["active"].as_bool() == Some(true))
            .or_else(|| arr.first())
    } else if let Some(arr) = v["accounts"].as_array() {
        arr.iter()
            .find(|a| a["active"].as_bool() == Some(true))
            .or_else(|| arr.first())
    } else {
        Some(&v)
    };
    if let Some(a) = candidate {
        id.email = non_empty_str(&a["email"])
            .or_else(|| non_empty_str(&a["username"]))
            .or_else(|| non_empty_str(&a["displayName"]))
            .map(str::to_string);
        id.account_key = non_empty_str(&a["id"])
            .or_else(|| non_empty_str(&a["userId"]))
            .or_else(|| id.email.as_deref())
            .map(str::to_string);
        id.workspace = non_empty_str(&a["workspace"])
            .or_else(|| non_empty_str(&a["url"]))
            .map(str::to_string);
        id.plan = non_empty_str(&a["plan"])
            .or_else(|| non_empty_str(&a["tier"]))
            .map(str::to_string);
    }
    id
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    for suffix in ["accounts.json", "secrets.json"] {
        for (rel, b64) in &snap.files {
            if rel == suffix || rel.ends_with(&format!("/{suffix}")) {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    if let Ok(raw) = std::str::from_utf8(&bytes) {
                        let id = parse_amp_identity_json(raw);
                        if id.email.is_some() || id.account_key.is_some() {
                            return id;
                        }
                    }
                }
            }
        }
    }
    for kr in &snap.keyring {
        let bytes = kr.secret_bytes();
        if let Ok(raw) = std::str::from_utf8(&bytes) {
            let id = parse_amp_identity_json(raw);
            if id.email.is_some() || id.account_key.is_some() {
                return id;
            }
        }
        if !kr.account.trim().is_empty() && kr.account != "default" && kr.account != "amp" {
            return AccountIdentity {
                account_key: Some(kr.account.clone()),
                email: kr.account.contains('@').then(|| kr.account.clone()),
                ..Default::default()
            };
        }
    }
    AccountIdentity::default()
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    for rel in [
        ".local/share/amp/accounts.json",
        ".local/share/amp/secrets.json",
        "data/amp/accounts.json",
        "data/amp/secrets.json",
    ] {
        if let Ok(raw) = std::fs::read_to_string(dir.join(rel)) {
            let id = parse_amp_identity_json(&raw);
            if id.email.is_some() || id.account_key.is_some() {
                return id;
            }
        }
    }
    AccountIdentity::default()
}

pub(crate) fn probe_native_status<D: AgentAccountDriver + ?Sized>(
    mgr: &AccountManager,
    agent: &AgentId,
    driver: &D,
    accounts: &[StoredAccount],
    active_id: Option<&str>,
) -> ToolNativeStatus {
    let mut st = mgr.probe_native_status_default(agent, driver, accounts, active_id);
    if let Some(key) = mgr
        .host_env("AMP_API_KEY")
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

pub(crate) fn resolve_launch_for_dirs(
    profile_home: &Path,
    host_home: &Path,
    acc: &StoredAccount,
    create_dirs: bool,
) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset = Vec::new();

    match acc.auth_kind {
        AccountAuthKind::Oauth => {
            // HostActive OAuth runs against the active host snapshot (keyring + ~/.local/share/amp);
            // mask host env overrides so they never hijack the selected OAuth account.
            env_unset.extend([
                "AMP_API_KEY".into(),
                "AMP_URL".into(),
                "AMP_SETTINGS_FILE".into(),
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
            let config_home = profile_home.join("config");
            let cache_home = profile_home.join("cache");
            let data_home = profile_home.join("data");
            let amp_cfg_dir = config_home.join("amp");
            if create_dirs {
                let _ = std::fs::create_dir_all(&amp_cfg_dir);
                let _ = std::fs::create_dir_all(cache_home.join("amp"));
                let _ = std::fs::create_dir_all(data_home.join("amp"));
                sync_host_skill_links(&amp_config_dir_for(host_home), &amp_cfg_dir);
            }

            env.insert("XDG_CONFIG_HOME".into(), config_home.display().to_string());
            env.insert("XDG_CACHE_HOME".into(), cache_home.display().to_string());
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            env.insert("XDG_DATA_HOME".into(), data_home.display().to_string());
            env_unset.push("AMP_SETTINGS_FILE".into());

            let mut fp_parts = Vec::new();
            if let Some(cfg) = &acc.api_config {
                let key = cfg.api_key.trim();
                if !key.is_empty() {
                    env.insert("AMP_API_KEY".into(), key.to_string());
                } else {
                    env_unset.push("AMP_API_KEY".into());
                }
                let url = cfg.base_url.trim();
                if !url.is_empty() {
                    env.insert("AMP_URL".into(), url.to_string());
                    fp_parts.push(format!("url={url}"));
                } else {
                    env_unset.push("AMP_URL".into());
                }
                for (k, v) in &cfg.extra_env {
                    let kk = k.trim();
                    if !kk.is_empty() {
                        env.insert(kk.to_string(), v.clone());
                        fp_parts.push(format!("{kk}={v}"));
                    }
                }
            } else {
                env_unset.push("AMP_API_KEY".into());
                env_unset.push("AMP_URL".into());
            }

            let extra_fingerprint = (!fp_parts.is_empty()).then(|| fp_parts.join("|"));
            AccountLaunchSpec {
                env,
                env_unset,
                data_dir: Some(amp_cfg_dir),
                auth_method: None,
                extra_fingerprint,
            }
        }
    }
}

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let home = mgr.profile_home(&acc.agent, &acc.id);
    resolve_launch_for_dirs(&home, mgr.home_dir(), acc, true)
}

/// Resolve `(env, env_unset)` directly from persisted `<base_dir>/accounts.json` for either a
/// specific account (inferred from `data_dir` when present) or the currently active Amp account.
pub(crate) fn resolve_history_env(data_dir: Option<&Path>) -> (BTreeMap<String, String>, Vec<String>) {
    let base_dir = crate::paths::base_dir();
    let agent = AgentId::builtin(super::ID);
    let target_acc_id = data_dir.and_then(|d| {
        let rel = d.strip_prefix(base_dir.join("accounts").join(super::ID)).ok()?;
        rel.components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .map(str::to_string)
    });
    let Some(acc) =
        crate::accounts::load_stored_account_from_disk(&agent, target_acc_id.as_deref()).or_else(
            || {
                target_acc_id
                    .as_ref()
                    .and_then(|_| crate::accounts::load_stored_account_from_disk(&agent, None))
            },
        )
    else {
        return (BTreeMap::new(), Vec::new());
    };
    let profile_home = base_dir
        .join("accounts")
        .join(super::ID)
        .join(&acc.id)
        .join("home");
    let spec = resolve_launch_for_dirs(&profile_home, &crate::paths::home(), &acc, false);
    (spec.env, spec.env_unset)
}

fn is_dir_symlink_or_junction(p: &Path) -> Option<bool> {
    let meta = std::fs::symlink_metadata(p).ok()?;
    let mut is_link = meta.file_type().is_symlink();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        is_link = is_link || (meta.file_attributes() & 0x0400) != 0;
    }
    Some(is_link)
}

fn unlink_dir_symlink(p: &Path) {
    if is_dir_symlink_or_junction(p) != Some(true) {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::fs::remove_dir(p);
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::remove_file(p);
    }
}

pub(crate) fn on_profile_deleted(profile_home: &Path) {
    let amp_cfg = profile_home.join("config").join("amp");
    let skills = amp_cfg.join("skills");
    // Check `skills` itself FIRST: if it is a symlink/junction into the host directory,
    // unlink it directly and never traverse through it into host `skills/skills`.
    match is_dir_symlink_or_junction(&skills) {
        Some(true) => unlink_dir_symlink(&skills),
        Some(false) => {
            unlink_dir_symlink(&skills.join("skills"));
        }
        None => {}
    }
    unlink_dir_symlink(&amp_cfg.join("commands"));
}

pub(crate) fn login_command() -> LoginCommandSpec {
    // HostActive OAuth login runs `amp login` while AccountLoginManager holds host_lock and backs
    // up/restores both host auth files and OS keyring entries matching `KEYRING_SPEC`.
    LoginCommandSpec {
        args: vec!["login".into()],
        transport: LoginTransport::Pty,
        env_set: vec![],
        env_unset: vec![
            "AMP_API_KEY".into(),
            "AMP_URL".into(),
            "AMP_SETTINGS_FILE".into(),
        ],
    }
}

pub(crate) fn exportable_profile_files(auth_kind: AccountAuthKind) -> &'static [&'static str] {
    match auth_kind {
        AccountAuthKind::Oauth => &[],
        AccountAuthKind::ApiKey => &["config/amp/settings.json"],
    }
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
        .host_env("AMP_API_KEY")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let build_api_key = |key: String| {
        let base_url = mgr.host_env("AMP_URL").unwrap_or_default();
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
            "account.ampNotLoggedIn",
            "AMP_API_KEY is not set on this machine.",
        ));
    }
    if !want_oauth {
        if let Some(key) = env_key {
            return Ok(build_api_key(key));
        }
    }

    let snap = host.take_snapshot(driver)?;
    if !snap.is_empty() {
        let identity = parse_host_identity(&snap);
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
        "account.ampNotLoggedIn",
        "No Amp credentials found in ~/.local/share/amp, OS keyring, or AMP_API_KEY. Run `amp login` first.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyring_spec_matches_real_amp_entries_and_excludes_apple_amp_services() {
        let mk = |service: &str, account: &str| {
            crate::keyring::KeyringEntry::from_bytes(
                service.into(),
                account.into(),
                None,
                b"{\"email\":\"alice@amp.test\"}",
            )
        };
        for apple_svc in [
            "com.apple.amp.mediaplayer",
            "com.apple.amp.artworkd",
            "com.apple.amp.devices",
        ] {
            let e = mk(apple_svc, "default");
            assert!(
                !crate::keyring::entry_matches_spec(&KEYRING_SPEC, &e),
                "KEYRING_SPEC must never match Apple service {apple_svc}"
            );
        }
        for (svc, acct) in [
            ("amp.cli.account", "alice@amp.test"),
            ("amp.cli.secrets", "custom"),
            ("sourcegraph-amp", "default"),
        ] {
            let e = mk(svc, acct);
            assert!(
                crate::keyring::entry_matches_spec(&KEYRING_SPEC, &e),
                "KEYRING_SPEC must match Amp service {svc}"
            );
        }

        // Verify parse_host_identity reads UTF-8 JSON stored in KeyringEntry.secret (not only secret_b64).
        let snap = SnapshotBundle {
            keyring: vec![mk("amp.cli.account", "default")],
            ..Default::default()
        };
        let ident = parse_host_identity(&snap);
        assert_eq!(ident.email.as_deref(), Some("alice@amp.test"));
    }

    #[test]
    fn host_auth_paths_excludes_settings_and_uses_home_relative_keys() {
        let home = PathBuf::from("/tmp/fake-home");
        let paths = host_auth_paths(&home);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().all(|(rel, _)| !rel.contains("settings.json")));
        assert!(paths
            .iter()
            .any(|(rel, _)| rel == ".local/share/amp/secrets.json"));
        assert!(paths
            .iter()
            .any(|(rel, _)| rel == ".local/share/amp/accounts.json"));
    }
}
