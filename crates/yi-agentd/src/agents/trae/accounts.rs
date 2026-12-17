//! TRAE CLI multi-account driver (`TRAE_HOME` isolated profiles, Personal/Enterprise SSO login,
//! and Enterprise PAT / custom base URL accounts).

use crate::accounts::{
    atomic_copy_restricted, atomic_write_restricted, decode_jwt_claims, find_matching_account,
    sync_host_skill_links, AccountDriverCapabilities, AccountLaunchSpec, AccountManager,
    CapturedAccount, LoginCommandSpec, LoginTransport, SnapshotBundle, StoredAccount,
};
use crate::agents::common::{is_safe_session_id, non_empty_str};
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{
    error_codes, AccountAuthKind, AccountIdentity, AccountIsolation, AgentAuthSchema, AgentId,
    AgentLoginFlowSpec, ApiKeyFieldSpec, ApiKeyFormSpec, AppError, LoginDialogKind,
    ToolNativeStatus,
};

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
    AccountDriverCapabilities {
        oauth_isolation: AccountIsolation::Isolated,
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
        isolation_chip_key: Some("chipIsolated".into()),
        login_flows: vec![
            AgentLoginFlowSpec {
                id: "personal".into(),
                mode: Some("personal".into()),
                dialog_kind: LoginDialogKind::Paste,
                title_key: "optLoginTraePersonal".into(),
                subtitle_key: Some("optLoginTraePersonalSub".into()),
                icon: "globe".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
            AgentLoginFlowSpec {
                id: "enterprise".into(),
                mode: Some("enterprise".into()),
                dialog_kind: LoginDialogKind::Paste,
                title_key: "optLoginTraeEnterprise".into(),
                subtitle_key: Some("optLoginTraeEnterpriseSub".into()),
                icon: "building".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
        ],
        relogin_mode: Some("relogin".into()),
        api_key_form: Some(ApiKeyFormSpec {
            key: ApiKeyFieldSpec {
                env: Some("TRAECLI_PERSONAL_ACCESS_TOKEN".into()),
                label: None,
                title_key: None,
                placeholder: Some("trae_pat_...".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: None,
                label: None,
                title_key: None,
                placeholder: Some("https://enterprise.trae.example".into()),
                advanced: true,
            }),
            model: None,
            auth_token: None,
            supports_provider: false,
            key_only: false,
            hint_key: Some("optApiKeyTraeSub".into()),
            name_title_key: None,
            add_title_key: Some("optApiKeyTrae".into()),
            add_subtitle_key: Some("optApiKeyTraeSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

/// Only report the real credential file `.trae/auth.json` with its home-relative key
/// (never non-credential `traecli.toml`), preventing false `logged_in: true` reports and
/// ensuring host snapshot restore targets `~/.trae/auth.json`.
pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    vec![(
        ".trae/auth.json".into(),
        home_dir.join(".trae").join("auth.json"),
    )]
}

pub(crate) fn parse_auth_json_identity(raw: &str) -> AccountIdentity {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return AccountIdentity::default();
    };
    let mut id = AccountIdentity::default();

    id.email = non_empty_str(&v["email"])
        .or_else(|| non_empty_str(&v["user"]["email"]))
        .or_else(|| non_empty_str(&v["trae"]["email"]))
        .or_else(|| non_empty_str(&v["display_name"]))
        .or_else(|| non_empty_str(&v["displayName"]))
        .or_else(|| non_empty_str(&v["trae"]["display_name"]))
        .or_else(|| non_empty_str(&v["trae"]["displayName"]))
        .map(str::to_string);

    id.account_key = non_empty_str(&v["user_id"])
        .or_else(|| non_empty_str(&v["userId"]))
        .or_else(|| non_empty_str(&v["trae"]["user_id"]))
        .or_else(|| non_empty_str(&v["trae"]["userId"]))
        .or_else(|| non_empty_str(&v["tokens"]["account_id"]))
        .map(str::to_string);

    id.plan = non_empty_str(&v["account_kind"])
        .or_else(|| non_empty_str(&v["accountKind"]))
        .or_else(|| non_empty_str(&v["trae"]["account_kind"]))
        .or_else(|| non_empty_str(&v["plan_type"]))
        .or_else(|| non_empty_str(&v["planType"]))
        .map(str::to_string);

    for jwt in [
        non_empty_str(&v["tokens"]["id_token"]),
        non_empty_str(&v["tokens"]["access_token"]),
        non_empty_str(&v["access_token"]),
        non_empty_str(&v["trae"]["access_token"]),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(claims) = decode_jwt_claims(jwt) {
            if id.email.is_none() {
                id.email = non_empty_str(&claims["email"])
                    .or_else(|| non_empty_str(&claims["name"]))
                    .map(str::to_string);
            }
            if id.account_key.is_none() {
                id.account_key = non_empty_str(&claims["sub"]).map(str::to_string);
            }
        }
    }

    if id.account_key.is_none() {
        id.account_key = id.email.clone();
    }
    id
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    std::fs::read_to_string(dir.join("auth.json"))
        .ok()
        .map(|raw| parse_auth_json_identity(&raw))
        .unwrap_or_default()
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    use base64::Engine;
    if let Some(b64) = snap
        .files
        .get(".trae/auth.json")
        .or_else(|| snap.files.get("auth.json"))
    {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
            if let Ok(raw) = std::str::from_utf8(&bytes) {
                return parse_auth_json_identity(raw);
            }
        }
    }
    AccountIdentity::default()
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &["TRAECLI_PERSONAL_ACCESS_TOKEN"]
}

pub(crate) fn probe_native_status(
    mgr: &AccountManager,
    accounts: &[StoredAccount],
) -> ToolNativeStatus {
    let env_override = mgr.present_env_overrides(native_env_override_vars());
    let auth_path = mgr.home_dir().join(".trae").join("auth.json");
    let env_pat = mgr
        .host_env("TRAECLI_PERSONAL_ACCESS_TOKEN")
        .filter(|s| !s.trim().is_empty());
    let env_matched_acc = env_pat.as_deref().and_then(|p| {
        accounts.iter().find(|a| {
            a.auth_kind == AccountAuthKind::ApiKey
                && a.api_config.as_ref().is_some_and(|c| c.api_key.trim() == p.trim())
        })
    });
    let env_api_key_matched_id = env_matched_acc.map(|a| a.id.clone());
    let raw_auth = read_nonempty_auth_json(&auth_path);
    let has_local_oauth = raw_auth.is_some();

    if env_pat.is_some() {
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("env_api_key".into()),
            email: env_matched_acc.and_then(|a| a.identity.email.clone()),
            plan: Some("enterprise-pat".into()),
            env_override,
            matched_account_id: env_api_key_matched_id.clone(),
            env_api_key_matched_id,
            has_local_oauth,
            detail: None,
            detail_i18n: None,
            actual: None,
        };
    }

    if let Some(raw) = raw_auth {
        let ident = parse_auth_json_identity(&raw);
        let matched = find_matching_account(accounts, &ident, AccountAuthKind::Oauth);
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("oauth".into()),
            email: ident.email,
            plan: ident.plan,
            env_override,
            matched_account_id: matched,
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
    let home = mgr.profile_home(&acc.agent, &acc.id);
    let _ = std::fs::create_dir_all(&home);
    sync_host_skill_links(&mgr.home_dir().join(".trae"), &home);

    let mut env = BTreeMap::new();
    env.insert("TRAE_HOME".into(), home.display().to_string());

    let mut auth_method = None;
    let mut env_unset = vec!["TRAECLI_PERSONAL_ACCESS_TOKEN".to_string()];
    let mut extra_fingerprint = None;

    if acc.auth_kind == AccountAuthKind::ApiKey {
        if let Some(cfg) = &acc.api_config {
            let key = cfg.api_key.trim();
            if !key.is_empty() {
                env.insert("TRAECLI_PERSONAL_ACCESS_TOKEN".into(), key.to_string());
                auth_method = Some("trae-tob-pat".into());
            }
            let base = cfg.base_url.trim();
            if !base.is_empty() {
                extra_fingerprint = Some(base.to_string());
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
        data_dir: Some(home),
        auth_method,
        extra_fingerprint,
    }
}

pub(crate) fn prepare_login_staging(staging_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(staging_dir)?;
    Ok(())
}

fn is_enterprise_profile(dir: &Path) -> bool {
    let ident = parse_profile_dir_identity(dir);
    ident.plan.as_deref().is_some_and(|p| {
        let low = p.to_ascii_lowercase();
        low.contains("enterprise") || low.contains("tob") || low.contains("sso")
    })
}

pub(crate) fn login_command(mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        let _ = std::fs::create_dir_all(dir);
        env_set.push(("TRAE_HOME".into(), dir.display().to_string()));
    }
    let enterprise = match mode {
        "enterprise" => true,
        "personal" => false,
        _ => staging_dir.is_some_and(is_enterprise_profile),
    };
    let args = if enterprise {
        vec!["login".into(), "--enterprise".into()]
    } else {
        vec!["login".into(), "--personal".into()]
    };
    LoginCommandSpec {
        args,
        transport: LoginTransport::Pty,
        env_set,
        env_unset: vec!["TRAECLI_PERSONAL_ACCESS_TOKEN".into()],
    }
}

/// Read `auth.json` only if it parses as a non-empty JSON object (rejecting `{}`, `{\n}`, `"null"`, etc.).
fn read_nonempty_auth_json(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.as_object().is_some_and(|m| !m.is_empty()).then_some(raw)
}

fn has_nonempty_auth_json(path: &Path) -> bool {
    read_nonempty_auth_json(path).is_some()
}

fn read_traecli_toml_base_url(toml_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(toml_path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        let Some((k, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim() != "base_url" {
            continue;
        }
        // Strip unquoted trailing comment before unquoting.
        let mut in_dq = false;
        let mut in_sq = false;
        let mut esc = false;
        let mut end = rhs.len();
        for (idx, ch) in rhs.char_indices() {
            if in_dq {
                if esc {
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == '"' {
                    in_dq = false;
                }
            } else if in_sq {
                if ch == '\'' {
                    in_sq = false;
                }
            } else {
                match ch {
                    '"' => in_dq = true,
                    '\'' => in_sq = true,
                    '#' => {
                        end = idx;
                        break;
                    }
                    _ => {}
                }
            }
        }
        let val = rhs[..end].trim();
        let unquoted = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            serde_json::from_str::<String>(val)
                .unwrap_or_else(|_| val[1..val.len() - 1].to_string())
        } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
            val[1..val.len() - 1].to_string()
        } else {
            val.to_string()
        };
        let clean = unquoted.trim();
        if !clean.is_empty() {
            return Some(clean.to_string());
        }
    }
    None
}

pub(crate) fn has_isolated_login_credentials(staging_dir: &Path) -> bool {
    has_nonempty_auth_json(&staging_dir.join("auth.json"))
}

pub(crate) fn exportable_profile_files(auth_kind: AccountAuthKind) -> &'static [&'static str] {
    match auth_kind {
        AccountAuthKind::Oauth => &["auth.json", "traecli.toml"],
        AccountAuthKind::ApiKey => &["traecli.toml"],
    }
}

fn update_traecli_toml_base_url(toml_path: &Path, base_url: Option<&str>) -> Result<()> {
    let encoded_line = match base_url {
        Some(b) => {
            if b.chars().any(|c| c.is_control()) {
                bail!("Invalid control character in TRAE base_url");
            }
            Some(format!("base_url = {}", serde_json::to_string(b)?))
        }
        None => None,
    };
    let existing = std::fs::read_to_string(toml_path).unwrap_or_default();
    if existing.is_empty() {
        if let Some(line) = encoded_line {
            atomic_write_restricted(toml_path, format!("{line}\n").as_bytes())?;
        }
        return Ok(());
    }
    let mut out = Vec::new();
    let mut in_top = true;
    let mut replaced = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_top && !replaced {
                if let Some(ref new_line) = encoded_line {
                    out.push(new_line.clone());
                    replaced = true;
                }
            }
            in_top = false;
            out.push(line.to_string());
            continue;
        }
        if in_top && !trimmed.starts_with('#') {
            if let Some((k, _)) = trimmed.split_once('=') {
                if k.trim() == "base_url" {
                    if let Some(ref new_line) = encoded_line {
                        if !replaced {
                            out.push(new_line.clone());
                            replaced = true;
                        }
                    }
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    if in_top && !replaced {
        if let Some(new_line) = encoded_line {
            out.push(new_line);
        }
    }
    let mut content = out.join("\n");
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if content.is_empty() {
        let _ = std::fs::remove_file(toml_path);
    } else {
        atomic_write_restricted(toml_path, content.as_bytes())?;
    }
    Ok(())
}

pub(crate) fn on_profile_saved(acc: &StoredAccount, profile_home: &Path) -> Result<()> {
    std::fs::create_dir_all(profile_home)?;
    if acc.auth_kind == AccountAuthKind::ApiKey {
        let base = acc
            .api_config
            .as_ref()
            .map(|c| c.base_url.trim())
            .filter(|s| !s.is_empty());
        update_traecli_toml_base_url(&profile_home.join("traecli.toml"), base)?;
    }
    Ok(())
}

fn host_trae_home(mgr: &AccountManager) -> PathBuf {
    if let Some(dir) = mgr.host_env("TRAE_HOME").filter(|s| !s.trim().is_empty()) {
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
    mgr.home_dir().join(".trae")
}

pub(crate) fn copy_session_history(
    mgr: &AccountManager,
    from_id: Option<&str>,
    src_file: Option<&Path>,
    to_acc: &StoredAccount,
    external_id: &str,
) -> Result<bool> {
    if !is_safe_session_id(external_id) {
        return Ok(false);
    }
    let agent = AgentId::builtin(super::ID);
    let resolved_src = match src_file {
        Some(p) => p.to_path_buf(),
        None => {
            let mut homes = match from_id {
                Some(fid) => vec![mgr.profile_home(&agent, fid)],
                None => vec![host_trae_home(mgr), mgr.home_dir().join(".trae")],
            };
            homes.dedup();
            let Some(found) = homes
                .into_iter()
                .find_map(|h| super::history::find_trae_file_in(&h, external_id))
            else {
                return Ok(false);
            };
            found
        }
    };
    let Ok(meta) = std::fs::symlink_metadata(&resolved_src) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(false);
    }
    let rel = crate::accounts::tail_after_dir(&resolved_src, "sessions")
        .filter(|r| {
            r.components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        })
        .unwrap_or_else(|| {
            resolved_src
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("rollout-{external_id}.jsonl")))
        });
    let dst_file = mgr.profile_home(&agent, &to_acc.id).join("sessions").join(rel);
    if resolved_src == dst_file {
        return Ok(true);
    }
    if let Some(parent) = dst_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_copy_restricted(&resolved_src, &dst_file)?;
    Ok(true)
}

pub(crate) fn capture_host(
    mgr: &AccountManager,
    agent: &AgentId,
    new_id: &str,
    source: Option<&str>,
) -> Result<CapturedAccount> {
    let host_home = mgr.home_dir().join(".trae");
    let auth_src = host_home.join("auth.json");
    let want_api_key = source == Some("apiKey");
    let want_oauth = source == Some("oauth");

    let env_pat = mgr
        .host_env("TRAECLI_PERSONAL_ACCESS_TOKEN")
        .filter(|s| !s.trim().is_empty());

    let capture_pat = |pat: String| -> CapturedAccount {
        let cfg_src = host_home.join("traecli.toml");
        let base_url = read_traecli_toml_base_url(&cfg_src).unwrap_or_default();
        if cfg_src.is_file() {
            let dst = mgr.profile_home(agent, new_id);
            let _ = std::fs::create_dir_all(&dst);
            let _ = atomic_copy_restricted(&cfg_src, &dst.join("traecli.toml"));
        }
        CapturedAccount {
            auth_kind: AccountAuthKind::ApiKey,
            identity: AccountIdentity {
                plan: Some("enterprise-pat".into()),
                workspace: (!base_url.is_empty()).then_some(base_url.clone()),
                ..Default::default()
            },
            api_config: Some(yi_proto::ApiKeyConfig {
                api_key: pat,
                base_url,
                ..Default::default()
            }),
            snapshot: None,
            set_active: false,
        }
    };

    if want_api_key {
        if let Some(pat) = env_pat {
            return Ok(capture_pat(pat));
        }
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.traeNotLoggedIn",
            "TRAECLI_PERSONAL_ACCESS_TOKEN is not set on this machine.",
        ));
    }
    if !want_oauth {
        if let Some(pat) = env_pat {
            return Ok(capture_pat(pat));
        }
    }

    if has_nonempty_auth_json(&auth_src) {
        let dst = mgr.profile_home(agent, new_id);
        std::fs::create_dir_all(&dst)?;
        atomic_copy_restricted(&auth_src, &dst.join("auth.json"))?;
        let cfg_src = host_home.join("traecli.toml");
        if cfg_src.is_file() {
            let _ = atomic_copy_restricted(&cfg_src, &dst.join("traecli.toml"));
        }
        let identity = parse_profile_dir_identity(&dst);
        return Ok(CapturedAccount {
            auth_kind: AccountAuthKind::Oauth,
            identity,
            api_config: None,
            snapshot: None,
            set_active: false,
        });
    }

    bail!(AppError::coded(
        error_codes::NOT_FOUND,
        "account.traeNotLoggedIn",
        "No TRAE CLI credentials found in ~/.trae/auth.json or TRAECLI_PERSONAL_ACCESS_TOKEN. Run `traecli login` first.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trae_auth_json_identity_without_empty_short_circuit() {
        let raw = r#"{"email":"","userId":"u_42","displayName":"Alice","accountKind":"personal"}"#;
        let id = parse_auth_json_identity(raw);
        assert_eq!(id.account_key.as_deref(), Some("u_42"));
        assert_eq!(id.email.as_deref(), Some("Alice"));
        assert_eq!(id.plan.as_deref(), Some("personal"));
    }

    #[test]
    fn updates_and_clears_base_url_and_rejects_control_chars() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("traecli.toml");
        update_traecli_toml_base_url(&p, Some("https://a.example")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap().trim(),
            r#"base_url = "https://a.example""#
        );
        update_traecli_toml_base_url(&p, Some("https://b.example")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap().trim(),
            r#"base_url = "https://b.example""#
        );
        assert!(update_traecli_toml_base_url(&p, Some("https://bad\ninject = 1")).is_err());
        update_traecli_toml_base_url(&p, None).unwrap();
        assert!(!p.exists());
    }
}
