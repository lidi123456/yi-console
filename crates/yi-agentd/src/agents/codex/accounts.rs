//! Codex-specific multi-account driver helpers (`CODEX_HOME` isolated profiles, `config.toml`
//! custom provider parsing & repair, `auth.json` JWT parsing, OAuth <-> ApiKey conversion,
//! and rollout provider synchronization across accounts).

use crate::accounts::{
    atomic_copy_restricted, atomic_write_restricted, decode_jwt_claims, err_account_not_found,
    find_matching_account, is_hard_linked, tail_after_dir, unique_label,
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount,
    LoginCommandSpec, LoginTransport, SnapshotBundle, StoredAccount,
};
use crate::keyring;
use anyhow::{bail, Result};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use yi_proto::{
    error_codes, AccountAuthKind, AccountIdentity, AccountIsolation, AccountProfileView,
    AccountState, ActualAuth, AgentId, ApiKeyConfig, AppError, ErrorDetail, ToolNativeStatus,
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

/// What a Codex home's config.toml makes Codex use, when it's a custom provider. `stored_key`: the account holds the key itself.
pub(crate) fn codex_actual(
    mgr: &AccountManager,
    home: &Path,
    stored_key: Option<&str>,
) -> Option<ActualAuth> {
    let p = codex_provider(&std::fs::read_to_string(home.join("config.toml")).ok()?)?;
    let key_set = stored_key.is_some_and(|k| !k.is_empty())
        || p.env_key
            .as_deref()
            .and_then(|k| mgr.host_env(k))
            .is_some();
    Some(codex_actual_auth(p, key_set))
}

fn host_env_for(mgr: &AccountManager, actual: &ActualAuth) -> Option<String> {
    actual.env_key.as_deref().and_then(|k| mgr.host_env(k))
}

/// A Codex account saved as one kind while its config.toml says another. `ApiKey`: keep the custom provider and store
/// its key (from the host variable named by `env_key`), so the account shows and fails over as what it is; the ChatGPT
/// login is kept in `auth.json.oauth-bak`. `Oauth`: drop the provider selection so the ChatGPT login is used (restoring that backup).
pub(crate) fn convert_codex(
    mgr: &AccountManager,
    account_id: &str,
    to: AccountAuthKind,
) -> Result<AccountProfileView> {
    let codex = AgentId::builtin(crate::agents::codex::ID);
    let home = mgr.profile_home(&codex, account_id);
    let backup = home.join("auth.json.oauth-bak");
    let (stored, active) = mgr.mutate_agent_accounts(&codex, |td| {
        let labels: Vec<String> = td
            .accounts
            .iter()
            .filter(|a| a.id != account_id)
            .map(|a| a.label.clone())
            .collect();
        let acc = td
            .accounts
            .iter_mut()
            .find(|a| a.id == account_id)
            .ok_or_else(|| err_account_not_found(account_id))?;
        match to {
            AccountAuthKind::ApiKey => {
                if acc.auth_kind == AccountAuthKind::ApiKey {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.alreadyApiKey",
                        "This account is already an API key account",
                    ));
                }
                let Some(actual) = codex_actual(mgr, &home, None) else {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.codexNoCustomProvider",
                        "This account's config.toml does not select a custom provider; it already uses ChatGPT authentication",
                    ));
                };
                let Some(env_key) = actual.env_key.clone() else {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.codexProviderMissingEnvKey",
                        format!(
                            "Provider {} has no env_key configured and cannot be converted to an API key account",
                            actual.provider
                        ),
                    )
                    .param("provider", actual.provider.as_str()));
                };
                let Some(key) = mgr.host_env(&env_key) else {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.codexEnvKeyNotSetConvert",
                        format!(
                            "Environment variable {env_key} is not set; cannot convert to an API key account"
                        ),
                    )
                    .param("envKey", env_key.as_str()));
                };
                let auth = home.join("auth.json");
                if auth.is_file() && !backup.exists() {
                    std::fs::copy(&auth, &backup)?;
                    crate::util::restrict_file(&backup);
                }
                let cfg = ApiKeyConfig {
                    api_key: key,
                    base_url: actual.base_url.clone().unwrap_or_default(),
                    provider_name: actual.provider.clone(),
                    ..Default::default()
                };
                ensure_codex_profile_files(&home, Some(&cfg))?;
                // A label that was the ChatGPT email would now name the wrong thing.
                if acc.identity.email.as_deref() == Some(acc.label.as_str()) || acc.label.is_empty()
                {
                    let names: Vec<&str> = labels.iter().map(String::as_str).collect();
                    acc.label = unique_label(format!("codex ({})", actual.provider), &names);
                }
                acc.auth_kind = AccountAuthKind::ApiKey;
                acc.identity = AccountIdentity {
                    plan: Some(actual.provider.clone()),
                    workspace: actual.base_url.clone(),
                    ..Default::default()
                };
                acc.api_config = Some(cfg);
            }
            AccountAuthKind::Oauth => {
                if acc.auth_kind == AccountAuthKind::ApiKey {
                    let raw = std::fs::read(&backup).map_err(|_| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "account.codexNoSavedChatgptAuth",
                            "This API key account has no saved ChatGPT login; use Re-login or capture the current login instead",
                        )
                    })?;
                    let auth = home.join("auth.json");
                    std::fs::write(&auth, &raw)?;
                    crate::util::restrict_file(&auth);
                    let _ = std::fs::remove_file(&backup);
                    acc.identity = parse_codex_auth_bytes(&raw).1;
                    acc.auth_kind = AccountAuthKind::Oauth;
                    acc.api_config = None;
                } else if codex_actual(mgr, &home, None).is_none() {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.alreadyChatgptAuth",
                        "This account is already using ChatGPT authentication",
                    ));
                }
                let cfg_path = home.join("config.toml");
                let raw = std::fs::read_to_string(&cfg_path).unwrap_or_default();
                std::fs::write(&cfg_path, strip_codex_provider(&raw))?;
                crate::util::restrict_file(&cfg_path);
            }
        }
        acc.updated_at = crate::util::now_ms();
        // The quota cached for the old kind (ChatGPT plan limits) isn't this account's any more.
        let _ = std::fs::remove_file(mgr.account_dir(&codex, account_id).join("quota.json"));
        Ok((acc.clone(), td.active_account_id.clone()))
    })?;
    mgr.set_runtime_state(&codex, account_id, AccountState::Ready, None);
    Ok(mgr.build_view(&stored, active.as_deref(), 0, None))
}

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset = Vec::new();
    let home = mgr.profile_home(&acc.agent, &acc.id);
    env.insert("CODEX_HOME".into(), home.display().to_string());

    let extra_fingerprint = acc.api_config.as_ref().map(|cfg| {
        format!(
            "\ncodex-cfg:{}|{}|{}",
            cfg.provider_name, cfg.base_url, cfg.default_model
        )
    });

    match acc.auth_kind {
        AccountAuthKind::Oauth => {
            env_unset.extend(
                ["OPENAI_API_KEY", "OPENAI_BASE_URL"]
                    .into_iter()
                    .map(String::from),
            );
            // A custom provider's key set on the host after the daemon started (Windows registry).
            if let Some(k) = codex_actual(mgr, &home, None).and_then(|a| a.env_key) {
                if std::env::var_os(&k).map_or(true, |v| v.is_empty()) {
                    if let Some(v) = mgr.host_env(&k) {
                        env.insert(k, v);
                    }
                }
            }
        }
        AccountAuthKind::ApiKey => {
            if let Some(cfg) = &acc.api_config {
                let _ = ensure_codex_profile_files_with_label(&home, Some(cfg), Some(&acc.label));
                // The profile's config.toml selects a custom provider: its key goes in the variable it reads,
                // and the base URL is the provider's own (built-in OpenAI uses `openai_base_url` in config.toml).
                let provider_key = codex_actual(mgr, &home, None).and_then(|a| a.env_key);
                if !cfg.api_key.is_empty() {
                    env.insert("OPENAI_API_KEY".into(), cfg.api_key.clone());
                    if let Some(k) = &provider_key {
                        env.insert(k.clone(), cfg.api_key.clone());
                    }
                }
                if !cfg.base_url.is_empty() && provider_key.is_none() {
                    env.insert("OPENAI_BASE_URL".into(), cfg.base_url.clone());
                } else {
                    env_unset.push("OPENAI_BASE_URL".into());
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
        data_dir: Some(home),
        auth_method: None,
        extra_fingerprint,
    }
}

pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    vec![(".codex/auth.json".to_string(), home_dir.join(".codex/auth.json"))]
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    if let Some(bytes) = snap.decode_file("auth.json") {
        return parse_codex_auth_bytes(&bytes).1;
    }
    AccountIdentity::default()
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    let ident = std::fs::read(dir.join("auth.json"))
        .ok()
        .map(|bytes| parse_codex_auth_bytes(&bytes).1)
        .unwrap_or_default();
    let _ = ensure_codex_profile_files(dir, None);
    ident
}

pub(crate) fn enrich_view(
    mgr: &AccountManager,
    acc: &StoredAccount,
    view: &mut AccountProfileView,
) {
    let home = mgr.profile_home(&acc.agent, &acc.id);
    if acc.auth_kind == AccountAuthKind::ApiKey {
        let _ =
            ensure_codex_profile_files_with_label(&home, acc.api_config.as_ref(), Some(&acc.label));
    }
    let key = acc
        .api_config
        .as_ref()
        .map(|c| c.api_key.as_str())
        .filter(|k| !k.is_empty());
    view.actual = codex_actual(mgr, &home, key);
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_HOME"]
}

pub(crate) fn probe_native_status(
    mgr: &AccountManager,
    accounts: &[StoredAccount],
) -> ToolNativeStatus {
    let env_override = mgr.present_env_overrides(native_env_override_vars());
    let native_home = mgr.home_dir().join(".codex");
    let auth_path = native_home.join("auth.json");
    let bytes = std::fs::read(&auth_path).ok().or_else(|| {
        keyring::snapshot(&super::KEYRING_SPEC).ok().and_then(|k| {
            k.into_iter()
                .find(|e| !e.secret.is_empty())
                .map(|e| e.secret.into_bytes())
        })
    });
    // config.toml decides what Codex really uses: a custom model_provider takes over from auth.json.
    if let Some(actual) = codex_actual(mgr, &native_home, None) {
        let has_oauth = bytes
            .as_deref()
            .is_some_and(|b| parse_codex_auth_bytes(b).0 == AccountAuthKind::Oauth);
        let logged_in = actual.key_set
            || (actual.method == "providerOpenaiAuth" && bytes.is_some())
            || actual.method == "providerNoAuth";
        let matched = find_codex_provider_account(
            mgr,
            accounts,
            &actual,
            host_env_for(mgr, &actual).as_deref(),
        );
        return ToolNativeStatus {
            logged_in,
            auth_method: Some(
                match actual.method.as_str() {
                    "providerApiKey" => "provider_api_key",
                    "providerOpenaiAuth" => "provider_openai_auth",
                    _ => "provider_no_auth",
                }
                .into(),
            ),
            email: None,
            plan: None,
            env_override: None,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: has_oauth,
            detail: None,
            detail_i18n: None,
            actual: Some(actual),
        };
    }
    if let Some(bytes) = bytes {
        let (ak, ident, key_opt) = parse_codex_auth_bytes(&bytes);
        let matched = find_matching_account(accounts, &ident, ak);
        let (detail, detail_i18n) = if key_opt.is_some() {
            (
                Some("Signed in with OPENAI_API_KEY".to_string()),
                Some(ErrorDetail::new("account.nativeCodexApiKey")),
            )
        } else {
            (None, None)
        };
        ToolNativeStatus {
            logged_in: true,
            actual: None,
            auth_method: Some(match ak {
                AccountAuthKind::Oauth => "chatgpt".into(),
                AccountAuthKind::ApiKey => "api_key".into(),
            }),
            email: ident.email,
            plan: ident.plan,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: ak == AccountAuthKind::Oauth,
            detail,
            detail_i18n,
        }
    } else {
        let has_env_key = mgr.host_env("OPENAI_API_KEY").is_some();
        let (detail, detail_i18n) = if has_env_key {
            (
                Some("Using host environment variable OPENAI_API_KEY".into()),
                Some(ErrorDetail::new("account.nativeEnvOpenaiApiKey")),
            )
        } else {
            (
                Some("No system ~/.codex login credentials detected".into()),
                Some(ErrorDetail::new("account.nativeNoCodexCredentials")),
            )
        };
        ToolNativeStatus {
            logged_in: has_env_key,
            actual: None,
            auth_method: has_env_key.then(|| "env_api_key".into()),
            email: None,
            plan: None,
            env_override,
            matched_account_id: None,
            env_api_key_matched_id: None,
            has_local_oauth: false,
            detail,
            detail_i18n,
        }
    }
}

pub(crate) fn capture_host(
    mgr: &AccountManager,
    agent: &AgentId,
    new_id: &str,
    source: Option<&str>,
) -> Result<CapturedAccount> {
    let src = mgr.home_dir().join(".codex");
    let cfg_raw = std::fs::read_to_string(src.join("config.toml")).ok();
    let provider = cfg_raw.as_deref().and_then(codex_provider);
    // Default to what Codex really uses: a custom provider with its own key wins over auth.json.
    let want_key = match source {
        Some("apiKey") => true,
        Some("oauth") => false,
        _ => provider.as_ref().is_some_and(|p| p.env_key.is_some()),
    };
    if want_key {
        let Some((p, env_key)) = provider.and_then(|p| p.env_key.clone().map(|k| (p, k))) else {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.codexCaptureNoProviderEnvKey",
                "~/.codex/config.toml does not select a custom provider with env_key; cannot capture as an API key account",
            ));
        };
        let Some(key) = mgr.host_env(&env_key) else {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.codexEnvKeyNotSetCapture",
                format!(
                    "Environment variable {env_key} is not set; cannot capture the API key for provider {}",
                    p.id
                ),
            )
            .param("envKey", env_key.as_str())
            .param("provider", p.id.as_str()));
        };
        let dst = mgr.profile_home(agent, new_id);
        std::fs::create_dir_all(&dst)?;
        if let Some(raw) = &cfg_raw {
            std::fs::write(dst.join("config.toml"), raw)?;
        }
        let cfg = ApiKeyConfig {
            api_key: key,
            base_url: p.base_url.clone().unwrap_or_default(),
            provider_name: p.id.clone(),
            ..Default::default()
        };
        ensure_codex_profile_files(&dst, Some(&cfg))?;
        let identity = AccountIdentity {
            plan: Some(p.id.clone()),
            workspace: p.base_url.clone(),
            ..Default::default()
        };
        Ok(CapturedAccount {
            auth_kind: AccountAuthKind::ApiKey,
            identity,
            api_config: Some(cfg),
            snapshot: None,
            set_active: false,
        })
    } else {
        let mut auth_bytes = std::fs::read(src.join("auth.json")).ok();
        if auth_bytes.is_none() {
            if let Ok(kr) = keyring::snapshot(&super::KEYRING_SPEC) {
                if let Some(item) = kr.into_iter().find(|e| !e.secret.is_empty()) {
                    auth_bytes = Some(item.secret.into_bytes());
                }
            }
        }
        let Some(bytes) = auth_bytes else {
            bail!(AppError::unauthorized(
                "account.codexNotLoggedIn",
                "Codex is not signed in or no credentials were found on this host; sign in locally or use in-app login",
            ));
        };
        let dst = mgr.profile_home(agent, new_id);
        std::fs::create_dir_all(&dst)?;
        let auth_path = dst.join("auth.json");
        std::fs::write(&auth_path, &bytes)?;
        crate::util::restrict_file(&auth_path);
        if let Some(raw) = &cfg_raw {
            // Capturing the login means using it: a custom provider in the host config would bypass it.
            std::fs::write(dst.join("config.toml"), strip_codex_provider(raw))?;
        }
        ensure_codex_profile_files(&dst, None)?;
        let (auth_kind, identity, key_opt) = parse_codex_auth_bytes(&bytes);
        let api_config = key_opt.map(|k| ApiKeyConfig {
            api_key: k,
            ..Default::default()
        });
        Ok(CapturedAccount {
            auth_kind,
            identity,
            api_config,
            snapshot: None,
            set_active: false,
        })
    }
}

pub(crate) fn on_profile_saved(
    acc: &StoredAccount,
    profile_home: &Path,
    is_import: bool,
) -> Result<()> {
    if is_import || acc.auth_kind == AccountAuthKind::ApiKey {
        ensure_codex_profile_files_with_label(
            profile_home,
            acc.api_config.as_ref(),
            Some(&acc.label),
        )?;
    }
    Ok(())
}

pub(crate) fn exportable_profile_files(auth_kind: AccountAuthKind) -> &'static [&'static str] {
    match auth_kind {
        AccountAuthKind::Oauth => &["auth.json", "config.toml"],
        AccountAuthKind::ApiKey => &["config.toml"],
    }
}

pub(crate) fn copy_session_history(
    mgr: &AccountManager,
    from_id: Option<&str>,
    src_file: Option<&Path>,
    to_acc: &StoredAccount,
    external_id: &str,
) -> Result<bool> {
    let codex = AgentId::builtin(crate::agents::codex::ID);
    let resolved_src = match src_file {
        Some(p) => p.to_path_buf(),
        None => {
            let src_home = match from_id {
                Some(fid) => mgr.profile_home(&codex, fid),
                None => mgr.home_dir().join(".codex"),
            };
            let Some(found) = find_jsonl_containing_id(&src_home.join("sessions"), external_id)
            else {
                return Ok(false);
            };
            found
        }
    };

    let dst_home = mgr.profile_home(&codex, &to_acc.id);
    if to_acc.auth_kind == AccountAuthKind::ApiKey {
        let _ = ensure_codex_profile_files_with_label(
            &dst_home,
            to_acc.api_config.as_ref(),
            Some(&to_acc.label),
        );
    }
    let rel = tail_after_dir(&resolved_src, "sessions")
        .or_else(|| resolved_src.file_name().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("migrated.jsonl"));
    let dst_file = dst_home.join("sessions").join(rel);
    let should_copy = if resolved_src == dst_file {
        false
    } else if !dst_file.exists() || is_hard_linked(&dst_file) {
        true
    } else {
        match (std::fs::metadata(&resolved_src), std::fs::metadata(&dst_file)) {
            (Ok(sm), Ok(dm)) => match (sm.modified().ok(), dm.modified().ok()) {
                (Some(s), Some(d)) => s >= d || sm.len() > dm.len(),
                _ => true,
            },
            _ => true,
        }
    };
    if should_copy {
        if let Some(parent) = dst_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Never hard-link Codex rollouts: rewriting provider metadata or appending
        // later turns in one account must not mutate the source account's rollout.
        atomic_copy_restricted(&resolved_src, &dst_file)?;
    }
    if let Err(e) = sync_codex_rollout_provider(mgr, Some(&dst_home), external_id) {
        crate::warn!("failed to sync Codex session provider {external_id}: {e:#}");
    }
    Ok(true)
}

/// Rewrite a Codex rollout's recorded provider (`session_meta.payload.model_provider` and
/// `event_msg.payload.thread_settings.model_provider_id`) to match `<codex_home>/config.toml`,
/// breaking any hard link and invalidating stale SQLite thread/history cache rows so `thread/resume`
/// succeeds across accounts using different providers (e.g. `openai` OAuth <-> custom API Key).
pub(crate) fn sync_codex_rollout_provider(
    mgr: &AccountManager,
    codex_home: Option<&Path>,
    external_id: &str,
) -> Result<bool> {
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| mgr.home_dir().join(".codex"));
    let target_provider = codex_active_provider_id(&home);
    let Some(rollout_file) = find_jsonl_containing_id(&home.join("sessions"), external_id) else {
        return Ok(false);
    };
    let raw = std::fs::read_to_string(&rollout_file)?;
    let mut changed = false;
    let mut out_lines = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            out_lines.push(line.to_string());
            continue;
        }
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(line) else {
            out_lines.push(line.to_string());
            continue;
        };
        let mut line_changed = false;
        match v.get("type").and_then(|t| t.as_str()) {
            Some("session_meta") => {
                if let Some(payload) = v.get_mut("payload").and_then(|p| p.as_object_mut()) {
                    if payload.get("model_provider").and_then(|m| m.as_str())
                        != Some(target_provider.as_str())
                    {
                        payload.insert(
                            "model_provider".to_string(),
                            serde_json::json!(target_provider),
                        );
                        line_changed = true;
                    }
                }
            }
            Some("event_msg") => {
                if let Some(ts) = v
                    .get_mut("payload")
                    .and_then(|p| p.get_mut("thread_settings"))
                    .and_then(|ts| ts.as_object_mut())
                {
                    if ts
                        .get("model_provider_id")
                        .and_then(|m| m.as_str())
                        .is_some_and(|m| m != target_provider.as_str())
                    {
                        ts.insert(
                            "model_provider_id".to_string(),
                            serde_json::json!(target_provider),
                        );
                        line_changed = true;
                    }
                }
            }
            _ => {}
        }
        if line_changed {
            changed = true;
            out_lines.push(serde_json::to_string(&v)?);
        } else {
            out_lines.push(line.to_string());
        }
    }
    if changed || is_hard_linked(&rollout_file) {
        let mut out = out_lines.join("\n");
        if raw.ends_with('\n') && !out.ends_with('\n') {
            out.push('\n');
        }
        // Atomic rename over the target replaces the directory entry, breaking any hard link
        // without risking a truncated/missing rollout file on write or disk-full error.
        atomic_write_restricted(&rollout_file, out.as_bytes())?;
    }

    let mut sqlite_cleared = false;
    if let Ok(rd) = std::fs::read_dir(&home) {
        let mut state_dbs = Vec::new();
        let mut history_dbs = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("state_") && name.ends_with(".sqlite") {
                state_dbs.push(p);
            } else if name.starts_with("thread_history_") && name.ends_with(".sqlite") {
                history_dbs.push(p);
            }
        }
        for db_path in state_dbs {
            if let Ok(conn) = rusqlite::Connection::open(&db_path) {
                let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
                let needs_delete = if changed {
                    true
                } else {
                    conn.query_row(
                        "SELECT model_provider, rollout_path FROM threads WHERE id = ?1",
                        rusqlite::params![external_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .ok()
                    .is_some_and(|(prov, rpath)| {
                        prov != target_provider || Path::new(&rpath) != rollout_file.as_path()
                    })
                };
                if needs_delete {
                    if let Ok(n) = conn.execute(
                        "DELETE FROM threads WHERE id = ?1",
                        rusqlite::params![external_id],
                    ) {
                        if n > 0 {
                            sqlite_cleared = true;
                        }
                    }
                }
            }
        }
        if changed || sqlite_cleared {
            for db_path in history_dbs {
                if let Ok(conn) = rusqlite::Connection::open(&db_path) {
                    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
                    for tbl in [
                        "thread_turns",
                        "thread_items",
                        "thread_history_projection_state",
                        "thread_realtime_items",
                    ] {
                        let sql = format!("DELETE FROM {tbl} WHERE thread_id = ?1");
                        let _ = conn.execute(&sql, rusqlite::params![external_id]);
                    }
                }
            }
        }
    }
    Ok(changed || sqlite_cleared)
}

pub(crate) fn login_command(mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        env_set.push(("CODEX_HOME".into(), dir.display().to_string()));
    }
    let (args, transport) = if mode == "device_auth" {
        (
            vec!["login".into(), "--device-auth".into()],
            LoginTransport::Piped,
        )
    } else {
        (vec!["login".into()], LoginTransport::Pty)
    };
    LoginCommandSpec {
        args,
        transport,
        env_set,
        env_unset: vec!["OPENAI_API_KEY".into(), "OPENAI_BASE_URL".into()],
    }
}

pub(crate) fn has_isolated_login_credentials(staging_dir: &Path) -> bool {
    staging_dir.join("auth.json").is_file()
}

fn find_jsonl_containing_id(dir: &Path, id: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_jsonl_containing_id(&p, id) {
                return Some(found);
            }
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && super::history::codex_stem_matches_id(&p, id)
        {
            return Some(p);
        }
    }
    None
}

pub(crate) fn parse_codex_auth_bytes(
    bytes: &[u8],
) -> (AccountAuthKind, AccountIdentity, Option<String>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return (AccountAuthKind::Oauth, AccountIdentity::default(), None);
    };
    if let Some(api_key) = v["OPENAI_API_KEY"].as_str().filter(|s| !s.is_empty()) {
        if v["tokens"].is_null() {
            return (
                AccountAuthKind::ApiKey,
                AccountIdentity::default(),
                Some(api_key.to_string()),
            );
        }
    }
    let mut ident = AccountIdentity::default();
    ident.account_key = v["tokens"]["account_id"].as_str().map(String::from);
    if let Some(id_tok) = v["tokens"]["id_token"].as_str() {
        if let Some(claims) = decode_jwt_claims(id_tok) {
            ident.email = claims["email"].as_str().map(String::from);
            let auth = &claims["https://api.openai.com/auth"];
            ident.plan = auth["chatgpt_plan_type"].as_str().map(String::from);
            if ident.account_key.is_none() {
                ident.account_key = auth["chatgpt_account_id"].as_str().map(String::from);
            }
        }
    }
    (AccountAuthKind::Oauth, ident, None)
}

/// The provider a Codex config.toml selects (root `model_provider`, or the active `profile`'s), unless it's the built-in OpenAI one.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CodexProvider {
    pub id: String,
    pub base_url: Option<String>,
    pub env_key: Option<String>,
    pub requires_openai_auth: bool,
    pub bearer_token: bool,
}

/// `key = value` lines of a TOML file with the table each is in. Enough for Codex's provider settings
/// (plain tables, string / bool values); arrays and inline tables come back as raw text.
fn toml_entries(cfg: &str) -> Vec<(Vec<String>, String, String, usize)> {
    let mut table: Vec<String> = vec![];
    let mut out = vec![];
    for (i, line) in cfg.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with("[[") {
            table = vec!["[[array]]".into()];
            continue;
        }
        if let Some(inner) = t.strip_prefix('[') {
            let inner = inner.split(']').next().unwrap_or("");
            table = toml_key_path(inner);
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let mut path = toml_key_path(k);
        let Some(key) = path.pop() else { continue };
        let mut full = table.clone();
        full.extend(path);
        out.push((full, key, toml_value(v.trim()), i));
    }
    out
}

/// `model_providers."my api"` -> ["model_providers", "my api"]
fn toml_key_path(s: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.trim().chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => quote = Some(c),
            (None, '.') => parts.push(std::mem::take(&mut cur).trim().to_string()),
            (None, c) => cur.push(c),
        }
    }
    parts.push(cur.trim().to_string());
    parts.retain(|p| !p.is_empty());
    parts
}

fn toml_value(v: &str) -> String {
    if let Some(rest) = v.strip_prefix('"') {
        let mut out = String::new();
        let mut esc = false;
        for c in rest.chars() {
            match (esc, c) {
                (true, 'n') => {
                    out.push('\n');
                    esc = false;
                }
                (true, 't') => {
                    out.push('\t');
                    esc = false;
                }
                (true, c) => {
                    out.push(c);
                    esc = false;
                }
                (false, '\\') => esc = true,
                (false, '"') => break,
                (false, c) => out.push(c),
            }
        }
        return out;
    }
    if let Some(rest) = v.strip_prefix('\'') {
        return rest.split('\'').next().unwrap_or("").to_string();
    }
    v.split('#').next().unwrap_or("").trim().to_string()
}

pub(crate) fn codex_active_provider_id(codex_home: &Path) -> String {
    std::fs::read_to_string(codex_home.join("config.toml"))
        .ok()
        .and_then(|raw| codex_provider(&raw))
        .map(|p| p.id)
        .unwrap_or_else(|| "openai".to_string())
}

pub(crate) fn codex_provider(cfg: &str) -> Option<CodexProvider> {
    let entries = toml_entries(cfg);
    let get = |table: &[&str], key: &str| {
        entries
            .iter()
            .find(|(t, k, _, _)| k == key && t.iter().map(String::as_str).eq(table.iter().copied()))
            .map(|e| e.2.clone())
    };
    let profile_provider = get(&[], "profile")
        .and_then(|p| get(&["profiles", p.as_str()], "model_provider"));
    let id = profile_provider
        .or_else(|| get(&[], "model_provider"))
        .filter(|id| !id.is_empty() && id != "openai")?;
    let sec = ["model_providers", id.as_str()];
    let nonempty = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    Some(CodexProvider {
        base_url: nonempty(get(&sec, "base_url")),
        env_key: nonempty(get(&sec, "env_key")),
        requires_openai_auth: get(&sec, "requires_openai_auth").as_deref() == Some("true"),
        bearer_token: nonempty(get(&sec, "experimental_bearer_token")).is_some(),
        id,
    })
}

fn codex_actual_auth(p: CodexProvider, key_set: bool) -> ActualAuth {
    let method = if p.env_key.is_some() || p.bearer_token {
        "providerApiKey"
    } else if p.requires_openai_auth {
        "providerOpenaiAuth"
    } else {
        "providerNoAuth"
    };
    ActualAuth {
        method: method.into(),
        key_set: key_set || p.bearer_token,
        provider: p.id,
        base_url: p.base_url,
        env_key: p.env_key,
    }
}

/// config.toml without the provider selection, so Codex uses its own login (root `model_provider`, and `profile` when that one picks the provider).
fn strip_codex_provider(cfg: &str) -> String {
    let entries = toml_entries(cfg);
    let profile = entries
        .iter()
        .find(|(t, k, _, _)| t.is_empty() && k == "profile")
        .map(|e| e.2.clone());
    let profile_picks = profile.as_deref().is_some_and(|p| {
        entries
            .iter()
            .any(|(t, k, _, _)| k == "model_provider" && t.len() == 2 && t[0] == "profiles" && t[1] == p)
    });
    let drop: HashSet<usize> = entries
        .iter()
        .filter(|(t, k, _, _)| t.is_empty() && (k == "model_provider" || (k == "profile" && profile_picks)))
        .map(|e| e.3)
        .collect();
    let mut s: String = cfg
        .lines()
        .enumerate()
        .filter(|(i, _)| !drop.contains(i))
        .map(|(_, l)| format!("{l}\n"))
        .collect();
    if !cfg.ends_with('\n') && s.ends_with('\n') {
        s.pop();
    }
    s
}

/// The custom provider's `base_url` in config.toml set to `url`.
fn set_codex_provider_base_url(cfg: &str, provider: &str, url: &str) -> String {
    let entries = toml_entries(cfg);
    let is_sec = |t: &Vec<String>| t.len() == 2 && t[0] == "model_providers" && t[1] == provider;
    let line = format!("base_url = {url:?}");
    let mut lines: Vec<String> = cfg.lines().map(String::from).collect();
    if let Some(e) = entries.iter().find(|(t, k, _, _)| is_sec(t) && k == "base_url") {
        if e.2 == url {
            return cfg.to_string();
        }
        lines[e.3] = line;
    } else if let Some(e) = entries.iter().find(|(t, _, _, _)| is_sec(t)) {
        lines.insert(e.3, line);
    } else {
        return cfg.to_string();
    }
    let mut s = lines.join("\n");
    if cfg.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// The saved account Codex is really using on the host: an API Key account holding the provider's key,
/// else one whose profile selects the same provider.
fn find_codex_provider_account(
    mgr: &AccountManager,
    accounts: &[StoredAccount],
    actual: &ActualAuth,
    host_key: Option<&str>,
) -> Option<String> {
    let codex = AgentId::builtin(crate::agents::codex::ID);
    let by_key = host_key.filter(|k| !k.is_empty()).and_then(|k| {
        accounts.iter().find(|a| {
            a.auth_kind == AccountAuthKind::ApiKey
                && a.api_config.as_ref().is_some_and(|c| c.api_key == k)
        })
    });
    by_key
        .or_else(|| {
            let mut same = accounts.iter().filter(|a| {
                codex_actual(mgr, &mgr.profile_home(&codex, &a.id), None)
                    .is_some_and(|x| x.provider == actual.provider && x.base_url == actual.base_url)
            });
            let first = same.next()?;
            // Several accounts on one provider: only an API Key account can be told apart (by its key).
            same.next().is_none().then_some(first)
        })
        .map(|a| a.id.clone())
}

fn url_host(url: &str) -> Option<&str> {
    let u = url.trim();
    let rest = u.split_once("://").map(|(_, r)| r).unwrap_or(u);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(h) = host_port.strip_prefix('[') {
        h.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

/// True when `url` points at OpenAI's own API (`api.openai.com` or regional `*.api.openai.com`),
/// which uses the built-in `openai` provider (with WebSocket transport and `openai_base_url`).
/// Third-party gateways must use a custom `[model_providers.<id>]` entry instead.
pub(crate) fn is_official_openai_base_url(url: &str) -> bool {
    const SUFFIX: &[u8] = b".api.openai.com";
    let Some(host) = url_host(url) else {
        return false;
    };
    let hb = host.as_bytes();
    host.eq_ignore_ascii_case("api.openai.com")
        || (hb.len() > SUFFIX.len()
            && hb[hb.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX))
}

fn is_reserved_codex_provider(id: &str) -> bool {
    matches!(
        id.to_ascii_lowercase().as_str(),
        "openai"
            | "amazon-bedrock"
            | "amazon-bedrock-runtime"
            | "gcp"
            | "ollama"
            | "lmstudio"
            | "ollama-chat"
    )
}

fn slugify_provider_id(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in raw.trim().chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
            prev_dash = false;
        } else if c.is_ascii() && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(['-', '_']).to_string();
    if trimmed.is_empty() {
        return None;
    }
    if is_reserved_codex_provider(&trimmed) {
        Some(format!("{trimmed}-custom"))
    } else {
        Some(trimmed)
    }
}

fn is_generic_codex_api_label(label: &str) -> bool {
    let t = label.trim();
    t.eq_ignore_ascii_case("codex api key")
        || t.strip_prefix("codex API Key #")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn has_codex_provider_section(cfg: &str, provider: &str) -> bool {
    cfg.lines().any(|line| {
        let t = line.trim();
        if t.starts_with("[[") {
            return false;
        }
        let Some(inner) = t.strip_prefix('[') else {
            return false;
        };
        let inner = inner.split(']').next().unwrap_or("");
        let path = toml_key_path(inner);
        path.len() >= 2 && path[0] == "model_providers" && path[1] == provider
    }) || toml_entries(cfg)
        .iter()
        .any(|(t, _, _, _)| t.len() >= 2 && t[0] == "model_providers" && t[1] == provider)
}

fn ensure_codex_provider_section(
    cfg: &str,
    provider: &str,
    base_url: &str,
    has_api_key: bool,
) -> String {
    if has_codex_provider_section(cfg, provider) {
        let mut out = if !base_url.is_empty() {
            set_codex_provider_base_url(cfg, provider, base_url)
        } else {
            cfg.to_string()
        };
        let entries = toml_entries(&out);
        let is_sec = |t: &Vec<String>| t.len() == 2 && t[0] == "model_providers" && t[1] == provider;
        let has_name = entries
            .iter()
            .any(|(t, k, v, _)| is_sec(t) && k == "name" && !v.trim().is_empty());
        let has_auth = entries.iter().any(|(t, k, v, _)| {
            (is_sec(t)
                && matches!(
                    k.as_str(),
                    "env_key" | "experimental_bearer_token" | "requires_openai_auth"
                )
                && !v.trim().is_empty())
                || (t.len() >= 3
                    && t[0] == "model_providers"
                    && t[1] == provider
                    && matches!(t[2].as_str(), "auth" | "gateway_oauth" | "aws"))
        });
        if !has_name || (!has_auth && has_api_key) {
            let mut lines: Vec<String> = out.lines().map(String::from).collect();
            let header_idx = lines.iter().position(|line| {
                let t = line.trim();
                if t.starts_with("[[") {
                    return false;
                }
                t.strip_prefix('[')
                    .map(|inner| toml_key_path(inner.split(']').next().unwrap_or("")))
                    .is_some_and(|p| p.len() == 2 && p[0] == "model_providers" && p[1] == provider)
            });
            if let Some(mut insert_at) = header_idx
                .map(|i| i + 1)
                .or_else(|| entries.iter().find(|(t, _, _, _)| is_sec(t)).map(|e| e.3))
            {
                if !has_name {
                    lines.insert(insert_at, format!("name = {provider:?}"));
                    insert_at += 1;
                }
                if !has_auth && has_api_key {
                    lines.insert(insert_at, "env_key = \"OPENAI_API_KEY\"".to_string());
                }
                out = lines.join("\n");
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        return out;
    }

    let sec_key = if provider
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        provider.to_string()
    } else {
        format!("{provider:?}")
    };
    let mut out = cfg.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.trim().is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(&format!("[model_providers.{sec_key}]\n"));
    out.push_str(&format!("name = {provider:?}\n"));
    if !base_url.is_empty() {
        out.push_str(&format!("base_url = {base_url:?}\n"));
    }
    if has_api_key {
        out.push_str("env_key = \"OPENAI_API_KEY\"\n");
    }
    out.push_str("wire_api = \"responses\"\n");
    out
}

/// Ensure `<codex_home>/config.toml` pins `cli_auth_credentials_store = "file"`, and for API-key
/// profiles configures custom `[model_providers.<id>]` (or `openai_base_url` for official regional
/// OpenAI endpoints), `auth.json` and optional `model` without mutating user-wide `~/.codex`.
pub(crate) fn ensure_codex_profile_files(
    codex_home: &Path,
    api_cfg: Option<&ApiKeyConfig>,
) -> Result<()> {
    ensure_codex_profile_files_with_label(codex_home, api_cfg, None)
}

pub(crate) fn ensure_codex_profile_files_with_label(
    codex_home: &Path,
    api_cfg: Option<&ApiKeyConfig>,
    label_hint: Option<&str>,
) -> Result<()> {
    std::fs::create_dir_all(codex_home)?;
    let cfg_path = codex_home.join("config.toml");
    let existing = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let default_model = api_cfg
        .map(|c| c.default_model.as_str().trim())
        .filter(|s| !s.is_empty());

    let updated = if let Some(cfg) = api_cfg {
        let base_url = cfg.base_url.trim();
        let req_provider = cfg.provider_name.trim();
        let custom_provider: Option<String> = if !req_provider.is_empty() {
            if has_codex_provider_section(&existing, req_provider)
                && !is_reserved_codex_provider(req_provider)
            {
                Some(req_provider.to_string())
            } else {
                let pid = slugify_provider_id(req_provider)
                    .or_else(|| url_host(base_url).and_then(slugify_provider_id))
                    .unwrap_or_else(|| "custom".to_string());
                (!base_url.is_empty() || has_codex_provider_section(&existing, &pid)).then_some(pid)
            }
        } else if !base_url.is_empty() && !is_official_openai_base_url(base_url) {
            let pid = codex_provider(&existing)
                .map(|p| p.id)
                .or_else(|| {
                    label_hint
                        .filter(|l| !is_generic_codex_api_label(l))
                        .and_then(slugify_provider_id)
                })
                .or_else(|| url_host(base_url).and_then(slugify_provider_id))
                .unwrap_or_else(|| "custom".to_string());
            Some(pid)
        } else {
            None
        };

        if let Some(pid) = custom_provider {
            let already_selected = codex_provider(&existing).is_some_and(|p| p.id == pid);
            let base_cfg = if already_selected {
                existing.clone()
            } else {
                strip_codex_provider(&existing)
            };
            let with_root = upsert_codex_config_toml_ex(
                &base_cfg,
                default_model,
                (!already_selected).then_some(pid.as_str()),
                Some(None),
            );
            let has_key = !cfg.api_key.trim().is_empty() || !cfg.auth_token.trim().is_empty();
            ensure_codex_provider_section(&with_root, &pid, base_url, has_key)
        } else {
            let stripped = strip_codex_provider(&existing);
            let openai_url = (!base_url.is_empty()).then_some(base_url);
            upsert_codex_config_toml_ex(&stripped, default_model, None, Some(openai_url))
        }
    } else {
        upsert_codex_config_toml(&existing, default_model)
    };

    if updated != existing {
        std::fs::write(&cfg_path, updated)?;
        crate::util::restrict_file(&cfg_path);
    }
    if let Some(cfg) = api_cfg {
        let key = if !cfg.api_key.is_empty() {
            Some(cfg.api_key.as_str())
        } else if !cfg.auth_token.is_empty() {
            Some(cfg.auth_token.as_str())
        } else {
            None
        };
        if let Some(k) = key {
            let auth_path = codex_home.join("auth.json");
            let body = serde_json::json!({ "OPENAI_API_KEY": k });
            std::fs::write(&auth_path, serde_json::to_string_pretty(&body)?)?;
            crate::util::restrict_file(&auth_path);
        }
    }
    Ok(())
}

fn upsert_codex_config_toml(existing: &str, default_model: Option<&str>) -> String {
    upsert_codex_config_toml_ex(existing, default_model, None, None)
}

fn upsert_codex_config_toml_ex(
    existing: &str,
    default_model: Option<&str>,
    set_model_provider: Option<&str>,
    openai_base_url: Option<Option<&str>>,
) -> String {
    let mut lines: Vec<String> = existing.lines().map(String::from).collect();
    // Root-level keys must appear before the first `[table]` header.
    let mut sec = lines
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .unwrap_or(lines.len());

    let matches_root_key = |line: &str, key: &str| {
        line.trim_start()
            .strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    };

    let set_root_key = |lines: &mut Vec<String>, sec: &mut usize, key: &str, val_toml: &str| {
        if let Some(idx) = lines[..*sec].iter().position(|l| matches_root_key(l, key)) {
            lines[idx] = format!("{key} = {val_toml}");
        } else {
            let mut insert_at = *sec;
            while insert_at > 0 && lines[insert_at - 1].trim().is_empty() {
                insert_at -= 1;
            }
            lines.insert(insert_at, format!("{key} = {val_toml}"));
            *sec += 1;
        }
    };

    let remove_root_key = |lines: &mut Vec<String>, sec: &mut usize, key: &str| {
        let mut i = 0;
        while i < *sec {
            if matches_root_key(&lines[i], key) {
                lines.remove(i);
                *sec -= 1;
            } else {
                i += 1;
            }
        }
    };

    set_root_key(&mut lines, &mut sec, "cli_auth_credentials_store", "\"file\"");
    if let Some(model) = default_model {
        set_root_key(&mut lines, &mut sec, "model", &format!("{model:?}"));
    }
    if let Some(mp) = set_model_provider {
        set_root_key(&mut lines, &mut sec, "model_provider", &format!("{mp:?}"));
    }
    if let Some(url_opt) = openai_base_url {
        match url_opt {
            Some(url) => set_root_key(&mut lines, &mut sec, "openai_base_url", &format!("{url:?}")),
            None => remove_root_key(&mut lines, &mut sec, "openai_base_url"),
        }
    }
    let mut s = lines.join("\n");
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{test_manager, SaveAccountRequest};
    use base64::Engine;

    fn temp_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("yi");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        (tmp, base, home)
    }

    const GATEWAY_CFG: &str = "model = \"gpt-6.1-sol\"\nmodel_provider = \"myapi\"\n[projects.'d:\\git\\x']\ntrust_level = \"trusted\"\n\n[model_providers.myapi]\nname = \"myapi\"\nbase_url = \"https://gw.example/api/v1\"\nenv_key = \"API_GATEWAY_KEY\" # the gateway's key\nwire_api = \"responses\"\n";

    fn write_codex_chatgpt_login(dir: &Path) {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"a@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"plus","chatgpt_account_id":"acct_1"}}"#);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            serde_json::json!({ "auth_mode": "chatgpt", "OPENAI_API_KEY": null, "tokens": { "id_token": format!("eyJhbGciOiJub25lIn0.{payload}.sig"), "account_id": "acct_1" } }).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn capture_codex_and_copy_session_history_for_switch() {
        let (_t, base, home) = temp_dirs();
        let native_codex = home.join(".codex");
        std::fs::create_dir_all(native_codex.join("sessions/2026/11/15")).unwrap();

        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"a@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"plus","chatgpt_account_id":"acct_1"}}"#);
        let jwt = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        std::fs::write(
            native_codex.join("auth.json"),
            serde_json::json!({ "tokens": { "id_token": jwt, "account_id": "acct_1" } })
                .to_string(),
        )
        .unwrap();

        let mgr = test_manager(base, home);
        let codex = AgentId::builtin(crate::agents::codex::ID);
        let a1 = mgr.capture(&codex, None).unwrap();
        assert_eq!(a1.label, "a@example.com");
        assert_eq!(a1.identity.plan.as_deref(), Some("plus"));
        assert!(a1.allow_auto_failover);

        // Capture a second time creates a distinct account.
        let a2 = mgr.capture(&codex, None).unwrap();
        assert_ne!(a1.id, a2.id);
        assert_eq!(a2.label, "a@example.com #2");

        // Failover prefers a2 over a1 when a1 is current.
        let cand = mgr
            .next_failover_candidate(&codex, Some(&a1.id), &[])
            .unwrap();
        assert_eq!(cand.id, a2.id);

        // Copy session rollout from a1 to a2.
        let rollout = mgr
            .profile_home(&codex, &a1.id)
            .join("sessions/2026/11/15/rollout-tid-1111.jsonl");
        std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
        std::fs::write(&rollout, "{\"type\":\"session_meta\"}\n").unwrap();
        assert!(mgr
            .copy_session_history_for_switch(&codex, Some(&a1.id), &a2.id, "tid-1111")
            .unwrap());
        assert!(mgr
            .profile_home(&codex, &a2.id)
            .join("sessions/2026/11/15/rollout-tid-1111.jsonl")
            .exists());
    }

    #[test]
    fn codex_config_toml_upsert_places_root_keys_before_sections() {
        let src = "model_reasoning_effort = \"high\"\n\n[projects.\"/tmp\"]\ntrust_level = \"trusted\"\n";
        let out = upsert_codex_config_toml(src, Some("gpt-5.4"));
        let store_pos = out.find("cli_auth_credentials_store = \"file\"").unwrap();
        let sec_pos = out.find("[projects.").unwrap();
        assert!(store_pos < sec_pos);
        assert!(out.contains("model = \"gpt-5.4\""));
    }

    #[test]
    fn codex_provider_is_read_from_config_toml() {
        let p = codex_provider(GATEWAY_CFG).unwrap();
        assert_eq!(
            p,
            CodexProvider {
                id: "myapi".into(),
                base_url: Some("https://gw.example/api/v1".into()),
                env_key: Some("API_GATEWAY_KEY".into()),
                requires_openai_auth: false,
                bearer_token: false
            }
        );
        assert!(codex_provider("model = \"x\"\n").is_none());
        assert!(codex_provider("model_provider = \"openai\"\n").is_none());
        // The active profile's provider wins; quoted table names.
        let prof = "profile = \"work\"\nmodel_provider = \"openai\"\n[profiles.work]\nmodel_provider = 'az ure'\n[model_providers.\"az ure\"]\nrequires_openai_auth = true\n";
        let p = codex_provider(prof).unwrap();
        assert_eq!(
            (p.id.as_str(), p.requires_openai_auth, p.env_key),
            ("az ure", true, None)
        );
        // Keys inside other tables don't count as the root selection.
        assert!(codex_provider("[profiles.x]\nmodel_provider = \"myapi\"\n").is_none());
        let stripped = strip_codex_provider(GATEWAY_CFG);
        assert!(
            codex_provider(&stripped).is_none()
                && stripped.contains("[model_providers.myapi]")
                && stripped.contains("model = \"gpt-6.1-sol\"")
        );
        assert!(codex_provider(&strip_codex_provider(prof)).is_none());
        let moved = set_codex_provider_base_url(GATEWAY_CFG, "myapi", "https://gw2.example/v1");
        assert_eq!(
            codex_provider(&moved).unwrap().base_url.as_deref(),
            Some("https://gw2.example/v1")
        );
    }

    #[test]
    fn codex_native_status_shows_the_provider_in_use() {
        let (_t, base, home) = temp_dirs();
        let native = home.join(".codex");
        write_codex_chatgpt_login(&native);
        std::fs::write(native.join("config.toml"), GATEWAY_CFG).unwrap();
        let mgr = test_manager(base, home);
        let codex = AgentId::builtin(crate::agents::codex::ID);
        mgr.set_test_env(&[("API_GATEWAY_KEY", "gw-secret")]);
        let st = mgr.probe_native_status(&codex, &[], None);
        assert!(st.logged_in);
        assert_eq!(st.auth_method.as_deref(), Some("provider_api_key"));
        assert_eq!(st.email, None, "the ChatGPT login isn't what Codex uses");
        assert!(st.has_local_oauth);
        let a = st.actual.unwrap();
        assert_eq!(
            (
                a.method.as_str(),
                a.provider.as_str(),
                a.env_key.as_deref(),
                a.key_set
            ),
            ("providerApiKey", "myapi", Some("API_GATEWAY_KEY"), true)
        );
        mgr.set_test_env(&[]);
        let st = mgr.probe_native_status(&codex, &[], None);
        assert!(!st.logged_in && !st.actual.unwrap().key_set);
        // Without a provider: the ChatGPT login as before.
        std::fs::write(mgr.home_dir().join(".codex/config.toml"), "model = \"x\"\n").unwrap();
        let st = mgr.probe_native_status(&codex, &[], None);
        assert_eq!(
            (st.auth_method.as_deref(), st.email.as_deref(), st.actual),
            (Some("chatgpt"), Some("a@example.com"), None)
        );
    }

    #[test]
    fn codex_capture_follows_the_provider_and_can_take_the_login_instead() {
        let (_t, base, home) = temp_dirs();
        let native = home.join(".codex");
        write_codex_chatgpt_login(&native);
        std::fs::write(native.join("config.toml"), GATEWAY_CFG).unwrap();
        let mgr = test_manager(base, home);
        let codex = AgentId::builtin(crate::agents::codex::ID);
        mgr.set_test_env(&[("API_GATEWAY_KEY", "gw-secret")]);
        let key = mgr.capture(&codex, None).unwrap();
        assert_eq!(key.auth_kind, AccountAuthKind::ApiKey);
        assert_eq!(key.label, "codex (myapi)");
        assert_eq!(key.actual.as_ref().unwrap().provider, "myapi");
        let res = mgr.resolve(&codex, Some(&key.id)).unwrap();
        assert_eq!(
            res.env.get("API_GATEWAY_KEY").map(String::as_str),
            Some("gw-secret")
        );
        assert!(
            !res.env.contains_key("OPENAI_BASE_URL")
                && res.env_unset.contains(&"OPENAI_BASE_URL".to_string())
        );
        let stored = mgr.all_accounts_for_agent(&codex);
        let st = mgr.probe_native_status(&codex, &stored, None);
        assert_eq!(st.matched_account_id.as_deref(), Some(key.id.as_str()));

        let login = mgr
            .capture_with_source(&codex, None, Some("oauth"))
            .unwrap();
        assert_eq!(
            (login.auth_kind, login.identity.email.as_deref(), login.actual.clone()),
            (AccountAuthKind::Oauth, Some("a@example.com"), None)
        );
        let cfg =
            std::fs::read_to_string(mgr.profile_home(&codex, &login.id).join("config.toml"))
                .unwrap();
        assert!(codex_provider(&cfg).is_none() && cfg.contains("gpt-6.1-sol"));
        mgr.set_test_env(&[]);
        assert!(mgr
            .capture_with_source(&codex, None, Some("apiKey"))
            .unwrap_err()
            .to_string()
            .contains("API_GATEWAY_KEY"));
    }

    #[test]
    fn codex_oauth_account_on_a_provider_converts_both_ways() {
        let (_t, base, home) = temp_dirs();
        let native = home.join(".codex");
        write_codex_chatgpt_login(&native);
        std::fs::write(native.join("config.toml"), "model = \"x\"\n").unwrap();
        let mgr = test_manager(base, home);
        let codex = AgentId::builtin(crate::agents::codex::ID);
        mgr.set_test_env(&[("API_GATEWAY_KEY", "gw-secret")]);
        let acc = mgr.capture(&codex, None).unwrap();
        let profile = mgr.profile_home(&codex, &acc.id);
        std::fs::write(profile.join("config.toml"), GATEWAY_CFG).unwrap();
        let view = mgr.build_view(&mgr.get_stored(&codex, &acc.id).unwrap(), None, 0, None);
        assert_eq!(
            (view.auth_kind, view.actual.as_ref().unwrap().method.as_str()),
            (AccountAuthKind::Oauth, "providerApiKey")
        );
        let res = mgr.resolve(&codex, Some(&acc.id)).unwrap();
        assert!(res.env.contains_key("API_GATEWAY_KEY") || std::env::var_os("API_GATEWAY_KEY").is_some());

        let key = convert_codex(&mgr, &acc.id, AccountAuthKind::ApiKey).unwrap();
        assert_eq!(
            (key.auth_kind, key.label.as_str(), key.identity.email.clone()),
            (AccountAuthKind::ApiKey, "codex (myapi)", None)
        );
        assert_eq!(
            key.api_config.as_ref().unwrap().base_url,
            "https://gw.example/api/v1"
        );
        assert!(profile.join("auth.json.oauth-bak").is_file());
        assert_eq!(
            mgr.resolve(&codex, Some(&acc.id))
                .unwrap()
                .env
                .get("API_GATEWAY_KEY")
                .map(String::as_str),
            Some("gw-secret")
        );
        assert!(convert_codex(&mgr, &acc.id, AccountAuthKind::ApiKey).is_err());

        let back = convert_codex(&mgr, &acc.id, AccountAuthKind::Oauth).unwrap();
        assert_eq!(
            (back.auth_kind, back.identity.email.as_deref(), back.actual),
            (AccountAuthKind::Oauth, Some("a@example.com"), None)
        );
        let auth = std::fs::read_to_string(profile.join("auth.json")).unwrap();
        assert!(auth.contains("acct_1") && !profile.join("auth.json.oauth-bak").exists());
        assert!(convert_codex(&mgr, &acc.id, AccountAuthKind::Oauth).is_err());
    }

    #[test]
    fn codex_api_key_custom_base_url_writes_provider_section_and_repairs_legacy_profiles() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let codex = AgentId::builtin(crate::agents::codex::ID);

        let turing = mgr
            .save(SaveAccountRequest {
                label: Some("turing".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-turing-123".into(),
                    base_url: "https://coding.efficient.center/api/v1".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(codex.clone())
            })
            .unwrap();
        let actual = turing.actual.as_ref().expect("custom provider configured");
        assert_eq!(actual.provider, "turing");
        assert_eq!(
            actual.base_url.as_deref(),
            Some("https://coding.efficient.center/api/v1")
        );
        assert_eq!(actual.env_key.as_deref(), Some("OPENAI_API_KEY"));
        assert!(actual.key_set);

        let cfg_raw =
            std::fs::read_to_string(mgr.profile_home(&codex, &turing.id).join("config.toml"))
                .unwrap();
        assert!(cfg_raw.contains("model_provider = \"turing\""));
        assert!(cfg_raw.contains("[model_providers.turing]"));
        assert!(cfg_raw.contains("wire_api = \"responses\""));

        let res1 = mgr.resolve(&codex, Some(&turing.id)).unwrap();
        assert_eq!(
            res1.env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-turing-123")
        );
        assert!(res1.env_unset.contains(&"OPENAI_BASE_URL".to_string()));

        // Simulate a legacy broken config.toml: resolve repairs it.
        let cfg_path = mgr.profile_home(&codex, &turing.id).join("config.toml");
        std::fs::write(&cfg_path, "cli_auth_credentials_store = \"file\"\n\n[projects.\"/data/git/yi-console\"]\ntrust_level = \"trusted\"\n").unwrap();
        let _ = mgr.resolve(&codex, Some(&turing.id)).unwrap();
        let repaired = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(
            repaired.find("model_provider = \"turing\"").unwrap()
                < repaired.find("[projects.").unwrap()
        );
        assert!(repaired.contains("[model_providers.turing]"));
        assert!(repaired.contains("base_url = \"https://coding.efficient.center/api/v1\""));

        // Explicit reserved provider name ("openai") is remapped to "openai-custom".
        // Changing `base_url` requires re-entering the API key rather than reusing `REDACTED`.
        let edited = mgr
            .save(SaveAccountRequest {
                id: Some(turing.id.clone()),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-turing-123".into(),
                    base_url: "https://gw2.example/v1".into(),
                    provider_name: "openai".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(codex.clone())
            })
            .unwrap();
        assert_eq!(edited.actual.as_ref().unwrap().provider, "openai-custom");
        assert_eq!(
            edited.actual.as_ref().unwrap().base_url.as_deref(),
            Some("https://gw2.example/v1")
        );
        let res2 = mgr.resolve(&codex, Some(&turing.id)).unwrap();
        assert_ne!(
            res1.fingerprint, res2.fingerprint,
            "base_url/provider change rotates launch fingerprint"
        );

        // Official regional OpenAI endpoint uses built-in `openai` provider with top-level `openai_base_url`.
        let regional = mgr
            .save(SaveAccountRequest {
                label: Some("OpenAI US".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-us-456".into(),
                    base_url: "https://us.api.openai.com/v1".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(codex.clone())
            })
            .unwrap();
        assert!(regional.actual.is_none());
        let reg_cfg =
            std::fs::read_to_string(mgr.profile_home(&codex, &regional.id).join("config.toml"))
                .unwrap();
        assert!(reg_cfg.contains("openai_base_url = \"https://us.api.openai.com/v1\""));
        assert!(codex_provider(&reg_cfg).is_none());

        // Clearing base_url removes `openai_base_url` (changing base_url requires re-entering the key).
        mgr.save(SaveAccountRequest {
            id: Some(regional.id.clone()),
            api_config: Some(ApiKeyConfig {
                api_key: "sk-us-456".into(),
                base_url: String::new(),
                ..Default::default()
            }),
            ..SaveAccountRequest::for_agent(codex.clone())
        })
        .unwrap();
        let cleared_cfg =
            std::fs::read_to_string(mgr.profile_home(&codex, &regional.id).join("config.toml"))
                .unwrap();
        assert!(!cleared_cfg.contains("openai_base_url"));
    }

    #[test]
    fn codex_switch_to_custom_provider_rewrites_rollout_and_clears_sqlite() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base.clone(), home);
        let codex = AgentId::builtin(crate::agents::codex::ID);

        let src_dir = base.join("seed-oauth");
        std::fs::create_dir_all(&src_dir).unwrap();
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"oauth@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"plus","chatgpt_account_id":"acct_1"}}"#);
        let jwt = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        std::fs::write(
            src_dir.join("auth.json"),
            serde_json::json!({ "tokens": { "id_token": jwt, "account_id": "acct_1" } })
                .to_string(),
        )
        .unwrap();
        let oauth_acc = mgr
            .save_oauth_from_dir(
                &codex,
                None,
                Some("oauth@example.com"),
                Some(&src_dir),
                None,
                true,
            )
            .unwrap();

        let api_acc = mgr
            .save(SaveAccountRequest {
                label: Some("turing".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-turing-123".into(),
                    base_url: "https://coding.efficient.center/api/v1".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(codex.clone())
            })
            .unwrap();

        let tid = "01a1ec12-7ea4-7053-81df-d752e04882eb";
        let rel = "sessions/2026/11/18/rollout-2026-11-18T08-33-17-01a1ec12-7ea4-7053-81df-d752e04882eb.jsonl";
        let src_rollout = mgr.profile_home(&codex, &oauth_acc.id).join(rel);
        std::fs::create_dir_all(src_rollout.parent().unwrap()).unwrap();
        let rollout_body = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"01a1ec12-7ea4-7053-81df-d752e04882eb\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"thread_settings_applied\",\"thread_id\":\"01a1ec12-7ea4-7053-81df-d752e04882eb\",\"thread_settings\":{\"model\":\"gpt-6.2-sol\",\"model_provider_id\":\"openai\"}}}\n"
        );
        std::fs::write(&src_rollout, rollout_body).unwrap();

        let dst_home = mgr.profile_home(&codex, &api_acc.id);
        let dst_rollout = dst_home.join(rel);
        std::fs::create_dir_all(dst_rollout.parent().unwrap()).unwrap();
        let _ = std::fs::hard_link(&src_rollout, &dst_rollout);

        let state_db = dst_home.join("state_5.sqlite");
        let conn = rusqlite::Connection::open(&state_db).unwrap();
        conn.execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, model_provider TEXT NOT NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads (id, rollout_path, model_provider) VALUES (?1, ?2, 'openai')",
            rusqlite::params![tid, src_rollout.display().to_string()],
        )
        .unwrap();

        let hist_db = dst_home.join("thread_history_1.sqlite");
        let hconn = rusqlite::Connection::open(&hist_db).unwrap();
        for sql in [
            "CREATE TABLE thread_turns (thread_id TEXT NOT NULL, turn_id TEXT NOT NULL)",
            "CREATE TABLE thread_items (thread_id TEXT NOT NULL, turn_id TEXT NOT NULL, item_id TEXT NOT NULL)",
            "CREATE TABLE thread_history_projection_state (thread_id TEXT PRIMARY KEY)",
            "CREATE TABLE thread_realtime_items (thread_id TEXT NOT NULL, item_id TEXT NOT NULL)",
        ] {
            hconn.execute(sql, []).unwrap();
        }
        hconn
            .execute(
                "INSERT INTO thread_turns (thread_id, turn_id) VALUES (?1, 't1')",
                rusqlite::params![tid],
            )
            .unwrap();
        hconn
            .execute(
                "INSERT INTO thread_history_projection_state (thread_id) VALUES (?1)",
                rusqlite::params![tid],
            )
            .unwrap();
        drop(conn);
        drop(hconn);

        assert!(mgr
            .copy_session_history_for_switch(&codex, Some(&oauth_acc.id), &api_acc.id, tid)
            .unwrap());

        let dst_text = std::fs::read_to_string(&dst_rollout).unwrap();
        assert!(dst_text.contains("\"model_provider\":\"turing\""), "{dst_text}");
        assert!(
            dst_text.contains("\"model_provider_id\":\"turing\""),
            "{dst_text}"
        );
        let src_text = std::fs::read_to_string(&src_rollout).unwrap();
        assert!(src_text.contains("\"model_provider\":\"openai\""), "{src_text}");
        assert!(
            src_text.contains("\"model_provider_id\":\"openai\""),
            "{src_text}"
        );

        let conn = rusqlite::Connection::open(&state_db).unwrap();
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                rusqlite::params![tid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0);
        let hconn = rusqlite::Connection::open(&hist_db).unwrap();
        let hcnt: i64 = hconn
            .query_row(
                "SELECT COUNT(*) FROM thread_turns WHERE thread_id = ?1",
                rusqlite::params![tid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hcnt, 0);

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            &dst_rollout,
            format!("{dst_text}{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"extra\"}}}}\n"),
        )
        .unwrap();
        assert!(mgr
            .copy_session_history_for_switch(&codex, Some(&api_acc.id), &oauth_acc.id, tid)
            .unwrap());
        let oauth_text = std::fs::read_to_string(&src_rollout).unwrap();
        assert!(
            oauth_text.contains("\"model_provider\":\"openai\""),
            "{oauth_text}"
        );
        assert!(
            oauth_text.contains("\"model_provider_id\":\"openai\""),
            "{oauth_text}"
        );
        assert!(oauth_text.contains("\"type\":\"extra\""), "{oauth_text}");
    }

    #[test]
    fn atomic_codex_rollout_copy_and_provider_sync_breaks_hardlink_without_leaving_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_manager(tmp.path().join("base"), tmp.path().join("home"));
        let codex = AgentId::builtin(crate::agents::codex::ID);
        let a1 = mgr
            .save(SaveAccountRequest {
                label: Some("Alpha".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                allow_auto_failover: Some(true),
                priority: Some(10),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-alpha".into(),
                    base_url: "https://gw1.example/v1".into(),
                    provider_name: "alpha".into(),
                    ..Default::default()
                }),
                activate: true,
                ..SaveAccountRequest::for_agent(codex.clone())
            })
            .unwrap();
        let a2 = mgr
            .save(SaveAccountRequest {
                label: Some("Turing".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                allow_auto_failover: Some(true),
                priority: Some(5),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-test".into(),
                    base_url: "https://example.invalid/v1".into(),
                    provider_name: "turing".into(),
                    ..Default::default()
                }),
                activate: false,
                ..SaveAccountRequest::for_agent(codex.clone())
            })
            .unwrap();

        let tid = "tid-atomic-1";
        let src_dir = mgr.profile_home(&codex, &a1.id).join("sessions/2026/11");
        let dst_dir = mgr.profile_home(&codex, &a2.id).join("sessions/2026/11");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        let src_rollout = src_dir.join(format!("rollout-{tid}.jsonl"));
        let dst_rollout = dst_dir.join(format!("rollout-{tid}.jsonl"));
        let original = "{\"type\":\"session_meta\",\"payload\":{\"model_provider\":\"alpha\"}}\n";
        std::fs::write(&src_rollout, original).unwrap();
        std::fs::hard_link(&src_rollout, &dst_rollout).unwrap();

        assert!(mgr
            .copy_session_history_for_switch(&codex, Some(&a1.id), &a2.id, tid)
            .unwrap());

        let dst_text = std::fs::read_to_string(&dst_rollout).unwrap();
        assert!(dst_text.contains("\"model_provider\":\"turing\""), "{dst_text}");
        assert_eq!(std::fs::read_to_string(&src_rollout).unwrap(), original);

        let _ = std::fs::remove_file(&dst_rollout);
        std::fs::hard_link(&src_rollout, &dst_rollout).unwrap();
        assert!(sync_codex_rollout_provider(&mgr, Some(&mgr.profile_home(&codex, &a2.id)), tid).unwrap());
        assert_eq!(std::fs::read_to_string(&src_rollout).unwrap(), original);
        assert!(std::fs::read_to_string(&dst_rollout)
            .unwrap()
            .contains("\"model_provider\":\"turing\""));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&src_rollout).unwrap().nlink(), 1);
            assert_eq!(std::fs::metadata(&dst_rollout).unwrap().nlink(), 1);
        }

        let leftovers: Vec<_> = std::fs::read_dir(&dst_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
    }

    #[test]
    fn copy_session_history_from_path_copies_codex_rollout_and_syncs_provider() {
        let (_t, base, home) = temp_dirs();
        let host_sessions = home.join(".codex/sessions/2026/11/28");
        std::fs::create_dir_all(&host_sessions).unwrap();
        let ext_id = "ext-codex-9999";
        let src_rollout = host_sessions.join(format!("rollout-2026-11-28T10-00-00-{ext_id}.jsonl"));
        std::fs::write(
            &src_rollout,
            r#"{"type":"session_meta","payload":{"id":"ext-codex-9999","model_provider":"openai"}}
"#,
        )
        .unwrap();

        let mgr = test_manager(base, home);
        let codex = AgentId::builtin(crate::agents::codex::ID);
        let api_acc = mgr
            .save(SaveAccountRequest {
                label: Some("Work API".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-test-123".into(),
                    base_url: "https://api.example.com/v1".into(),
                    provider_name: "custom_api".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(codex.clone())
            })
            .unwrap();

        assert!(mgr
            .copy_session_history_from_path(&codex, Some(&src_rollout), &api_acc.id, ext_id)
            .unwrap());

        let dst_rollout = mgr
            .profile_home(&codex, &api_acc.id)
            .join(format!("sessions/2026/11/28/rollout-2026-11-28T10-00-00-{ext_id}.jsonl"));
        assert!(dst_rollout.is_file());
        let dst_text = std::fs::read_to_string(&dst_rollout).unwrap();
        assert!(
            dst_text.contains("\"model_provider\":\"custom_api\""),
            "{dst_text}"
        );

        assert!(!crate::agents::codex::history::codex_stem_matches_id(
            &src_rollout,
            "ext-codex-999"
        ));
        assert!(crate::agents::codex::history::codex_stem_matches_id(&src_rollout, ext_id));
    }

    #[test]
    fn is_official_openai_base_url_handles_non_ascii_hosts_safely() {
        assert!(is_official_openai_base_url("https://api.openai.com/v1"));
        assert!(is_official_openai_base_url("https://us.api.openai.com:443/v1"));
        assert!(!is_official_openai_base_url("https://api.openai.com.evil.example/v1"));
        assert!(!is_official_openai_base_url("https://api.openai.com\u{4e2d}\u{6587}.example/v1"));
        assert!(!is_official_openai_base_url("https://\u{6d4b}\u{8bd5}api.openai.com/v1"));
    }
}
