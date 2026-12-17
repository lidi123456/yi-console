//! GitHub Copilot CLI multi-account driver (`COPILOT_HOME` isolated profiles, OAuth device-code
//! login with plaintext profile token isolation, and `COPILOT_GITHUB_TOKEN` PAT accounts).

use crate::accounts::{
    atomic_write_restricted, find_matching_account, sync_host_skill_links,
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount,
    LoginCommandSpec, LoginTransport, SnapshotBundle, StoredAccount,
};
use crate::agents::common::non_empty_str;
use crate::keyring;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use yi_proto::{
    AccountAuthKind, AccountIdentity, AccountIsolation, AgentAuthSchema, AgentId,
    AgentLoginFlowSpec, ApiKeyFieldSpec, ApiKeyFormSpec, AppError, LoginDialogKind,
    ToolNativeStatus,
};

pub(crate) const KEYRING_SPEC: crate::keyring::KeyringSpec = crate::keyring::KeyringSpec {
    prefixes: &["copilot-cli"],
    known_pairs: &[("copilot-cli", "default")],
    scoped_services: &[],
};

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
        login_flows: vec![AgentLoginFlowSpec {
            id: "device".into(),
            mode: Some("device".into()),
            dialog_kind: LoginDialogKind::Device,
            title_key: "optLoginCopilotDevice".into(),
            subtitle_key: Some("optLoginCopilotDeviceSub".into()),
            icon: "key".into(),
            local_only: false,
            terminal_command: None,
            terminal_title_key: None,
            terminal_step_key: None,
            terminal_note_key: None,
        }],
        relogin_mode: Some("device".into()),
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("COPILOT_GITHUB_TOKEN".into()),
                label: None,
                title_key: None,
                placeholder: Some("github_pat_...".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("COPILOT_GH_HOST".into()),
                label: None,
                title_key: None,
                placeholder: Some("github.com / company.ghe.com".into()),
                advanced: true,
            }),
            model: Some(ApiKeyFieldSpec {
                env: Some("COPILOT_MODEL".into()),
                label: None,
                title_key: None,
                placeholder: None,
                advanced: true,
            }),
            auth_token: None,
            supports_provider: false,
            key_only: false,
            hint_key: Some("optApiKeyCopilotSub".into()),
            name_title_key: None,
            add_title_key: Some("optApiKeyCopilot".into()),
            add_subtitle_key: Some("optApiKeyCopilotSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

/// Normalize a GitHub host value (`https://github.com/`, `HTTPS://company.ghe.com/`) to a bare
/// hostname, returning `None` when empty or equal to default `github.com`.
pub(crate) fn normalize_gh_host_for_env(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if let Some((_, rest)) = s.split_once("://") {
        s = rest;
    }
    let s = s.trim_end_matches('/');
    if s.is_empty() || s.eq_ignore_ascii_case("github.com") {
        None
    } else {
        Some(s.to_string())
    }
}

/// Extract `(login, host, token)` from Copilot's `config.json` when plaintext token storage is enabled.
pub(crate) fn read_config_token(
    config_path: &Path,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let raw = std::fs::read_to_string(config_path).ok()?;
    parse_config_token_str(&raw)
}

fn parse_config_token_str(
    raw: &str,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let last_user = v["last_logged_in_user"].as_object();
    let login = last_user
        .and_then(|u| u.get("login"))
        .and_then(non_empty_str)
        .map(str::to_string);
    let host = last_user
        .and_then(|u| u.get("host"))
        .and_then(non_empty_str)
        .map(str::to_string);
    let token = v["copilot_tokens"]
        .as_object()
        .and_then(|m| {
            if let (Some(h), Some(l)) = (host.as_deref(), login.as_deref()) {
                m.get(&format!("{h}:{l}")).and_then(non_empty_str)
            } else {
                None
            }
            .or_else(|| m.values().find_map(non_empty_str))
        })
        .map(str::to_string);
    Some((login, host, token))
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    let Some((login, host, _)) = read_config_token(&dir.join("config.json")) else {
        return AccountIdentity::default();
    };
    AccountIdentity {
        email: login.clone(),
        account_key: login,
        workspace: host,
        plan: None,
    }
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    use base64::Engine;
    if let Some(b64) = snap.files.get(".copilot/config.json") {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
            if let Ok(raw) = std::str::from_utf8(&bytes) {
                if let Some((login, host, _)) = parse_config_token_str(raw) {
                    return AccountIdentity {
                        email: login.clone(),
                        account_key: login,
                        workspace: host,
                        plan: None,
                    };
                }
            }
        }
    }
    AccountIdentity::default()
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &["COPILOT_GITHUB_TOKEN", "COPILOT_GH_HOST", "COPILOT_MODEL"]
}

pub(crate) fn probe_native_status(
    mgr: &AccountManager,
    accounts: &[StoredAccount],
) -> ToolNativeStatus {
    let env_override = mgr.present_env_overrides(native_env_override_vars());
    let host_cfg = mgr.home_dir().join(".copilot").join("config.json");
    let parsed = read_config_token(&host_cfg);
    let (login, host, file_tok) = parsed.unwrap_or((None, None, None));
    let has_keyring = keyring::snapshot(&KEYRING_SPEC)
        .ok()
        .is_some_and(|ks| ks.iter().any(|e| !e.secret.trim().is_empty()));
    let env_tok = mgr
        .host_env("COPILOT_GITHUB_TOKEN")
        .filter(|s| !s.trim().is_empty());

    let has_local_oauth = file_tok.is_some() || has_keyring;
    let ident = AccountIdentity {
        email: login.clone(),
        account_key: login.clone(),
        workspace: host,
        plan: None,
    };
    let oauth_matched = if has_local_oauth {
        find_matching_account(accounts, &ident, AccountAuthKind::Oauth)
    } else {
        None
    };
    let env_matched_acc = env_tok.as_deref().and_then(|t| {
        accounts.iter().find(|a| {
            a.auth_kind == AccountAuthKind::ApiKey
                && a.api_config
                    .as_ref()
                    .is_some_and(|c| c.api_key.trim() == t.trim())
        })
    });
    let env_matched = env_matched_acc.map(|a| a.id.clone());

    // Match Copilot CLI & capture_host priority: COPILOT_GITHUB_TOKEN takes precedence over local OAuth.
    // Never attribute an unsaved env PAT to a saved local OAuth account.
    if env_tok.is_some() {
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("env_api_key".into()),
            email: env_matched_acc.and_then(|a| a.identity.email.clone()),
            plan: None,
            env_override,
            matched_account_id: env_matched.clone(),
            env_api_key_matched_id: env_matched,
            has_local_oauth,
            detail: None,
            detail_i18n: None,
            actual: None,
        };
    }

    if has_local_oauth {
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("oauth".into()),
            email: login,
            plan: None,
            env_override,
            matched_account_id: oauth_matched,
            env_api_key_matched_id: None,
            has_local_oauth: true,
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

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let dir = mgr.profile_home(&acc.agent, &acc.id);
    let _ = std::fs::create_dir_all(&dir);
    sync_host_skill_links(&mgr.home_dir().join(".copilot"), &dir);
    env.insert("COPILOT_HOME".into(), dir.display().to_string());

    // Always strip Copilot-specific host overrides unless explicitly provided by this account,
    // while keeping GH_TOKEN/GITHUB_TOKEN untouched so agent shell `gh` commands keep working.
    let mut env_unset: Vec<String> = vec![
        "COPILOT_GITHUB_TOKEN".into(),
        "COPILOT_GH_HOST".into(),
        "COPILOT_MODEL".into(),
    ];

    match acc.auth_kind {
        AccountAuthKind::ApiKey => {
            if let Some(cfg) = &acc.api_config {
                if !cfg.api_key.trim().is_empty() {
                    env.insert("COPILOT_GITHUB_TOKEN".into(), cfg.api_key.trim().to_string());
                }
                if let Some(h) = normalize_gh_host_for_env(&cfg.base_url) {
                    env.insert("COPILOT_GH_HOST".into(), h);
                }
                if !cfg.default_model.trim().is_empty() {
                    env.insert("COPILOT_MODEL".into(), cfg.default_model.trim().to_string());
                }
                for (k, v) in &cfg.extra_env {
                    if !k.is_empty() {
                        env.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        AccountAuthKind::Oauth => {
            let cfg_path = dir.join("config.json");
            if let Some((_, host, Some(tok))) = read_config_token(&cfg_path) {
                crate::util::restrict_file(&cfg_path);
                env.insert("COPILOT_GITHUB_TOKEN".into(), tok);
                if let Some(h) = host.as_deref().and_then(normalize_gh_host_for_env) {
                    env.insert("COPILOT_GH_HOST".into(), h);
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
    let cfg = home_dir.join(".copilot").join("config.json");
    if read_config_token(&cfg).and_then(|(_, _, tok)| tok).is_some() {
        vec![(".copilot/config.json".to_string(), cfg)]
    } else {
        vec![]
    }
}

fn run_gh_bounded(args: &[&str], timeout: Duration) -> Option<String> {
    use std::io::Read;
    let mut cmd = std::process::Command::new("gh");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(64 * 1024).read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break false,
        }
    };
    let bytes = reader.join().ok()?;
    if !ok {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes).trim().to_string();
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }
    Some(text)
}

pub(crate) fn capture_host(
    mgr: &AccountManager,
    agent: &AgentId,
    new_id: &str,
    source: Option<&str>,
) -> Result<CapturedAccount> {
    let host_cfg = mgr.home_dir().join(".copilot").join("config.json");
    let dst = mgr.profile_home(agent, new_id);
    let want_api_key = source == Some("apiKey");
    let want_oauth = source == Some("oauth");

    // 1. Capture COPILOT_GITHUB_TOKEN from host environment unless caller explicitly asked for OAuth.
    if !want_oauth {
        if let Some(tok) = mgr
            .host_env("COPILOT_GITHUB_TOKEN")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            let host = mgr.host_env("COPILOT_GH_HOST").unwrap_or_default();
            return Ok(CapturedAccount {
                auth_kind: AccountAuthKind::ApiKey,
                identity: AccountIdentity {
                    workspace: (!host.is_empty()).then_some(host.clone()),
                    ..Default::default()
                },
                api_config: Some(yi_proto::ApiKeyConfig {
                    api_key: tok,
                    base_url: host,
                    ..Default::default()
                }),
                snapshot: None,
                set_active: false,
            });
        }
        if want_api_key {
            bail!(AppError::unauthorized(
                "account.copilotNotLoggedIn",
                "COPILOT_GITHUB_TOKEN is not set in the host environment",
            ));
        }
    }

    // 2. Check OS keyring entries matching KEYRING_SPEC first (with metadata from host config.json).
    let (cfg_login, cfg_host, cfg_tok) = read_config_token(&host_cfg).unwrap_or((None, None, None));
    if let Ok(entries) = keyring::snapshot(&KEYRING_SPEC) {
        if let Some(entry) = entries.into_iter().find(|e| !e.secret.trim().is_empty()) {
            let tok = entry.secret.trim().to_string();
            let host_str = cfg_host.as_deref().unwrap_or("https://github.com");
            let login_str = cfg_login
                .as_deref()
                .or_else(|| {
                    let acc = entry.account.trim();
                    (!acc.is_empty() && acc != "default").then_some(acc)
                })
                .unwrap_or("");
            let login_opt = (!login_str.is_empty()).then(|| login_str.to_string());
            let content = json!({
                "last_logged_in_user": { "host": host_str, "login": login_str },
                "copilot_tokens": { format!("{host_str}:{login_str}"): tok }
            });
            std::fs::create_dir_all(&dst)?;
            atomic_write_restricted(&dst.join("config.json"), content.to_string().as_bytes())?;
            return Ok(CapturedAccount {
                auth_kind: AccountAuthKind::Oauth,
                identity: AccountIdentity {
                    email: login_opt.clone(),
                    account_key: login_opt,
                    workspace: Some(host_str.to_string()),
                    plan: None,
                },
                api_config: None,
                snapshot: None,
                set_active: false,
            });
        }
    }

    // 3. Plaintext token stored in host ~/.copilot/config.json.
    if let Some(tok) = cfg_tok {
        let host_str = cfg_host.as_deref().unwrap_or("https://github.com");
        let login_str = cfg_login.as_deref().unwrap_or("");
        let content = json!({
            "last_logged_in_user": { "host": host_str, "login": login_str },
            "copilot_tokens": { format!("{host_str}:{login_str}"): tok }
        });
        std::fs::create_dir_all(&dst)?;
        atomic_write_restricted(&dst.join("config.json"), content.to_string().as_bytes())?;
        return Ok(CapturedAccount {
            auth_kind: AccountAuthKind::Oauth,
            identity: AccountIdentity {
                email: cfg_login.clone(),
                account_key: cfg_login,
                workspace: cfg_host,
                plan: None,
            },
            api_config: None,
            snapshot: None,
            set_active: false,
        });
    }

    // 4. Fallback: try bounded `gh auth token` if GitHub CLI is logged in on this machine.
    if let Some(tok) = run_gh_bounded(&["auth", "token"], Duration::from_secs(5)) {
        let login = run_gh_bounded(&["api", "user", "--jq", ".login"], Duration::from_secs(5))
            .filter(|s| !s.eq_ignore_ascii_case("null"));
        let login_str = login.as_deref().unwrap_or("");
        let content = json!({
            "last_logged_in_user": { "host": "https://github.com", "login": login_str },
            "copilot_tokens": { format!("https://github.com:{login_str}"): tok }
        });
        std::fs::create_dir_all(&dst)?;
        atomic_write_restricted(&dst.join("config.json"), content.to_string().as_bytes())?;
        return Ok(CapturedAccount {
            auth_kind: AccountAuthKind::Oauth,
            identity: AccountIdentity {
                email: login.clone(),
                account_key: login,
                workspace: Some("https://github.com".into()),
                plan: None,
            },
            api_config: None,
            snapshot: None,
            set_active: false,
        });
    }

    bail!(AppError::unauthorized(
        "account.copilotNotLoggedIn",
        "GitHub Copilot is not signed in on this machine; use Device Code sign-in or add a fine-grained PAT",
    ))
}

fn host_copilot_home(mgr: &AccountManager) -> PathBuf {
    if let Some(dir) = mgr
        .host_env("COPILOT_HOME")
        .filter(|s| !s.trim().is_empty())
    {
        let trimmed = dir.trim();
        if trimmed == "~" {
            return mgr.home_dir().to_path_buf();
        }
        if let Some(rest) = trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
        {
            return mgr.home_dir().join(rest);
        }
        return crate::paths::expand(trimmed);
    }
    mgr.home_dir().join(".copilot")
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
            let mut homes = match from_id {
                Some(fid) => vec![mgr.profile_home(&agent, fid)],
                None => vec![host_copilot_home(mgr), mgr.home_dir().join(".copilot")],
            };
            homes.dedup();
            homes.into_iter().find_map(|h| {
                let cand = h.join("session-state").join(external_id);
                let meta = std::fs::symlink_metadata(&cand).ok()?;
                (!meta.file_type().is_symlink() && meta.is_dir()).then_some(cand)
            })
        }
    };
    let Some(src_dir) = src_dir else {
        return Ok(false);
    };
    let Ok(dir_meta) = std::fs::symlink_metadata(&src_dir) else {
        return Ok(false);
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Ok(false);
    }
    let dst_dir = mgr
        .profile_home(&agent, &to_acc.id)
        .join("session-state")
        .join(external_id);
    if src_dir == dst_dir {
        return Ok(true);
    }
    let mut copied = false;
    for name in ["events.jsonl", "workspace.yaml"] {
        let sf = src_dir.join(name);
        if std::fs::symlink_metadata(&sf)
            .ok()
            .is_some_and(|m| !m.file_type().is_symlink() && m.is_file())
        {
            std::fs::create_dir_all(&dst_dir)?;
            crate::accounts::atomic_copy_restricted(&sf, &dst_dir.join(name))?;
            copied = true;
        }
    }
    Ok(copied)
}

pub(crate) fn prepare_login_staging(staging_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(staging_dir)?;
    let settings = json!({ "storeTokenPlaintext": true });
    atomic_write_restricted(
        &staging_dir.join("settings.json"),
        settings.to_string().as_bytes(),
    )?;
    Ok(())
}

pub(crate) fn login_command(staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        env_set.push(("COPILOT_HOME".into(), dir.display().to_string()));
    }
    LoginCommandSpec {
        args: vec!["login".into(), "--device-code".into()],
        transport: LoginTransport::Pty,
        env_set,
        env_unset: vec![
            "COPILOT_GITHUB_TOKEN".into(),
            "GH_TOKEN".into(),
            "GITHUB_TOKEN".into(),
            "COPILOT_GH_HOST".into(),
        ],
    }
}

pub(crate) fn has_isolated_login_credentials(staging_dir: &Path) -> bool {
    let cfg_path = staging_dir.join("config.json");
    let has = read_config_token(&cfg_path)
        .and_then(|(_, _, tok)| tok)
        .is_some();
    if has {
        // Lock down plaintext token written by `copilot login --device-code` to 0o600.
        crate::util::restrict_file(&cfg_path);
    }
    has
}

pub(crate) fn exportable_profile_files(auth_kind: AccountAuthKind) -> &'static [&'static str] {
    match auth_kind {
        AccountAuthKind::Oauth => &["config.json", "settings.json"],
        AccountAuthKind::ApiKey => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{test_manager, SaveAccountRequest};
    use yi_proto::ApiKeyConfig;

    #[test]
    fn copilot_pat_launch_sets_token_without_unsetting_gh_token() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_manager(tmp.path().join("yi"), tmp.path().join("home"));
        let id = AgentId::builtin(crate::agents::github_copilot::ID);
        let saved = mgr
            .save(SaveAccountRequest {
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "github_pat_test_123".into(),
                    base_url: "https://company.ghe.com/".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(id.clone())
            })
            .unwrap();
        let resolved = mgr.resolve(&id, Some(&saved.id)).unwrap();
        assert_eq!(
            resolved.env.get("COPILOT_GITHUB_TOKEN").map(String::as_str),
            Some("github_pat_test_123")
        );
        assert_eq!(
            resolved.env.get("COPILOT_GH_HOST").map(String::as_str),
            Some("company.ghe.com")
        );
        assert!(!resolved.env_unset.iter().any(|k| k == "GH_TOKEN" || k == "GITHUB_TOKEN"));
        assert!(resolved.env_unset.iter().any(|k| k == "COPILOT_MODEL"));
    }
}
