//! Kimi Code CLI multi-account driver (`KIMI_CODE_HOME` pure file isolation, RFC 8628 device-code
//! login for China / Global regions, and Kimi Code / Moonshot Open Platform API keys).

use crate::accounts::{
    atomic_copy_restricted, atomic_write_restricted, find_matching_account, sync_host_skill_links,
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, CapturedAccount,
    LoginCommandSpec, LoginTransport, SnapshotBundle, StoredAccount,
};
use crate::agents::common::non_empty_str;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{
    AccountAuthKind, AccountIdentity, AccountIsolation, AgentAuthSchema, AgentId,
    AgentLoginFlowSpec, ApiKeyConfig, ApiKeyFieldSpec, ApiKeyFormSpec, AppError, LoginDialogKind,
    ToolNativeStatus,
};

pub(crate) const KIMI_CN_CODING_BASE: &str = "https://api.kimi.com/coding/v1";
pub(crate) const KIMI_GLOBAL_CODING_BASE: &str = "https://api.kimi.ai/coding/v1";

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
                id: "device-cn".into(),
                mode: Some("device-cn".into()),
                dialog_kind: LoginDialogKind::Device,
                title_key: "optLoginKimiCn".into(),
                subtitle_key: Some("optLoginKimiCnSub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            },
            AgentLoginFlowSpec {
                id: "device-global".into(),
                mode: Some("device-global".into()),
                dialog_kind: LoginDialogKind::Device,
                title_key: "optLoginKimiGlobal".into(),
                subtitle_key: Some("optLoginKimiGlobalSub".into()),
                icon: "globe".into(),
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
                env: Some("KIMI_API_KEY".into()),
                label: None,
                title_key: None,
                placeholder: Some("sk-kimi-... / sk-...".into()),
                advanced: false,
            },
            base_url: Some(ApiKeyFieldSpec {
                env: Some("KIMI_CODE_BASE_URL".into()),
                label: None,
                title_key: None,
                placeholder: Some("https://api.kimi.com/coding/v1".into()),
                advanced: false,
            }),
            model: Some(ApiKeyFieldSpec {
                env: None,
                label: None,
                title_key: None,
                placeholder: Some("kimi-k2.5".into()),
                advanced: true,
            }),
            auth_token: None,
            supports_provider: false,
            key_only: false,
            hint_key: Some("optApiKeyKimiSub".into()),
            name_title_key: None,
            add_title_key: Some("optApiKeyKimi".into()),
            add_subtitle_key: Some("optApiKeyKimiSub".into()),
        }),
        supports_convert: false,
        supports_endpoint_test: false,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct KimiOAuthCred {
    pub(crate) file_path: PathBuf,
    pub(crate) access_token: String,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_at_ms: Option<i64>,
    pub(crate) base_url: Option<String>,
    pub(crate) identity: Option<String>,
    pub(crate) is_global: bool,
}

fn read_region_file(home_dir: &Path) -> Option<String> {
    std::fs::read_to_string(home_dir.join("region"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_oauth_cred_json(raw: &str, file_path: PathBuf, region_hint: Option<&str>, base_from_cfg: Option<&str>) -> Option<KimiOAuthCred> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let access_token = non_empty_str(&v["access_token"])
        .or_else(|| non_empty_str(&v["accessToken"]))
        .or_else(|| non_empty_str(&v["token"]))?
        .to_string();
    let refresh_token = non_empty_str(&v["refresh_token"])
        .or_else(|| non_empty_str(&v["refreshToken"]))
        .map(str::to_string);
    let expires_at_ms = v["expires_at"]
        .as_i64()
        .or_else(|| v["expiresAt"].as_i64())
        .or_else(|| v["expires_at"].as_f64().map(|f| f as i64))
        .or_else(|| v["expiresAt"].as_f64().map(|f| f as i64))
        .filter(|&n| n > 0)
        .map(|n| if n > 10_000_000_000 { n } else { n * 1000 });
    let fname = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let raw_region = non_empty_str(&v["region"]).or(region_hint);
    let base_url = non_empty_str(&v["base_url"])
        .or_else(|| non_empty_str(&v["baseUrl"]))
        .map(str::to_string)
        .or_else(|| {
            raw_region.map(|r| {
                if r.eq_ignore_ascii_case("global") {
                    KIMI_GLOBAL_CODING_BASE.to_string()
                } else {
                    KIMI_CN_CODING_BASE.to_string()
                }
            })
        })
        .or_else(|| base_from_cfg.map(str::to_string));
    let is_global = raw_region.is_some_and(|r| r.eq_ignore_ascii_case("global"))
        || base_url
            .as_deref()
            .is_some_and(|b| b.to_ascii_lowercase().contains("kimi.ai"))
        || fname.contains("kimi-code-env-");
    let identity = non_empty_str(&v["email"])
        .or_else(|| non_empty_str(&v["user"]["email"]))
        .or_else(|| non_empty_str(&v["user"]["name"]))
        .or_else(|| non_empty_str(&v["account_id"]))
        .map(str::to_string);
    Some(KimiOAuthCred {
        file_path,
        access_token,
        refresh_token,
        expires_at_ms,
        base_url,
        identity,
        is_global,
    })
}

/// Read OAuth credentials strictly from `<home_dir>/credentials/*.json` (does not fall back to `config.toml` inline API keys).
/// Prioritizes credential files matching `<home_dir>/region` (`mainland-cn` -> `kimi-code.json`,
/// `global` -> `kimi-code-env-*.json`), then newest mtime descending, then filename.
pub(crate) fn read_oauth_credentials(home_dir: &Path) -> Option<KimiOAuthCred> {
    let base_from_cfg = read_config_base_url(&home_dir.join("config.toml"));
    let region_hint = read_region_file(home_dir);
    let creds_dir = home_dir.join("credentials");
    let rd = std::fs::read_dir(&creds_dir).ok()?;
    let mut files: Vec<(PathBuf, Option<std::time::SystemTime>)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("json"))
        .map(|p| {
            let mtime = std::fs::metadata(&p).ok().and_then(|m| m.modified().ok());
            (p, mtime)
        })
        .collect();
    let region_low = region_hint.as_deref().map(|r| r.to_ascii_lowercase());
    let region_rank = |p: &Path| -> u8 {
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        match region_low.as_deref() {
            Some("global") => {
                if fname.starts_with("kimi-code-env-") {
                    0
                } else if fname == "kimi-code.json" {
                    1
                } else {
                    2
                }
            }
            Some("mainland-cn" | "cn") => {
                if fname == "kimi-code.json" {
                    0
                } else if fname.starts_with("kimi-code-env-") {
                    1
                } else {
                    2
                }
            }
            _ => 0,
        }
    };
    files.sort_by(|a, b| {
        region_rank(&a.0)
            .cmp(&region_rank(&b.0))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    for (p, _) in files {
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        if let Some(cred) = parse_oauth_cred_json(
            &raw,
            p,
            region_hint.as_deref(),
            base_from_cfg.as_deref(),
        ) {
            return Some(cred);
        }
    }
    None
}

/// Extract `(access_token, base_url_hint, identity_hint)` from a Kimi home's `credentials/` dir or `config.toml`.
pub(crate) fn read_home_auth(home_dir: &Path) -> Option<(String, Option<String>, Option<String>)> {
    if let Some(c) = read_oauth_credentials(home_dir) {
        return Some((c.access_token, c.base_url, c.identity));
    }
    let cfg_path = home_dir.join("config.toml");
    if let Some(key) = read_config_api_key(&cfg_path) {
        return Some((key, read_config_base_url(&cfg_path), None));
    }
    None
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

/// Extract a single direct TOML subtable key from `rest` (after `providers.` or `models.`),
/// rejecting nested subtables such as `providers.kimi_code.oauth`.
fn single_toml_subkey(rest: &str) -> Option<String> {
    let r = rest.trim();
    if r.is_empty() {
        return None;
    }
    if r.starts_with('"') {
        let mut escaped = false;
        for (idx, ch) in r.char_indices().skip(1) {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                if idx + 1 == r.len() {
                    let unq = serde_json::from_str::<String>(r)
                        .unwrap_or_else(|_| r[1..idx].to_string());
                    return (!unq.is_empty()).then_some(unq);
                }
                return None;
            }
        }
        return None;
    }
    if r.starts_with('\'') {
        let end = r[1..].find('\'')?;
        if 1 + end + 1 == r.len() {
            let unq = r[1..1 + end].to_string();
            return (!unq.is_empty()).then_some(unq);
        }
        return None;
    }
    if r.contains('.') {
        return None;
    }
    Some(r.to_string())
}

/// Section-aware parser for Kimi's `config.toml` that resolves only the active `[providers.<name>]`
/// section (ignoring unrelated sections, `[[...]]` array tables, and nested subtables).
fn parse_kimi_active_provider(text: &str) -> (Option<String>, Option<String>) {
    let mut section = String::new();
    let mut default_model: Option<String> = None;
    let mut model_providers: BTreeMap<String, String> = BTreeMap::new();
    let mut provider_urls: BTreeMap<String, String> = BTreeMap::new();
    let mut provider_keys: BTreeMap<String, String> = BTreeMap::new();
    let mut provider_order: Vec<String> = Vec::new();

    for line in text.lines() {
        let trimmed = strip_toml_inline_comment(line).trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("[[") && trimmed.ends_with("]]") && trimmed.len() >= 4 {
            // Array-of-tables header starts a new non-provider section so subsequent keys
            // never overwrite an earlier `[providers.*]` table.
            section = format!("__array__:{}", trimmed[2..trimmed.len() - 2].trim());
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed[1..trimmed.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = unquote_toml_str(v);
        if val.is_empty() {
            continue;
        }
        if section.is_empty() {
            if key == "default_model" {
                default_model = Some(val);
            }
        } else if let Some(model_rest) = section.strip_prefix("models.") {
            if let Some(mname) = single_toml_subkey(model_rest) {
                if key == "provider" {
                    model_providers.insert(mname, val);
                }
            }
        } else if let Some(prov_rest) = section.strip_prefix("providers.") {
            if let Some(pname) = single_toml_subkey(prov_rest) {
                if !provider_order.contains(&pname) {
                    provider_order.push(pname.clone());
                }
                match key {
                    "base_url" => {
                        provider_urls.insert(pname, val);
                    }
                    "api_key" => {
                        provider_keys.insert(pname, val);
                    }
                    _ => {}
                }
            }
        }
    }

    let chosen_provider = default_model
        .as_deref()
        .and_then(|dm| model_providers.get(dm))
        .cloned()
        .or_else(|| provider_order.first().cloned());

    match chosen_provider {
        Some(p) => (provider_urls.remove(&p), provider_keys.remove(&p)),
        None => (None, None),
    }
}

pub(crate) fn read_config_base_url(config_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_path).ok()?;
    parse_kimi_active_provider(&text).0
}

pub(crate) fn read_config_api_key(config_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_path).ok()?;
    parse_kimi_active_provider(&text).1
}

fn validate_toml_single_line(field: &str, val: &str) -> Result<String> {
    if val.chars().any(|c| c.is_control()) {
        bail!("Invalid control character in Kimi {field}");
    }
    Ok(serde_json::to_string(val)?)
}

fn extract_url_host(url: &str) -> Option<String> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') {
        return None;
    }
    let host = authority.split(':').next()?.trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn is_official_kimi_or_moonshot_host(url: &str) -> bool {
    matches!(
        extract_url_host(url).as_deref(),
        Some("api.kimi.com" | "api.kimi.ai" | "api.moonshot.cn" | "api.moonshot.ai")
    )
}

fn is_coding_endpoint(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    low.contains("/coding")
}

fn write_api_key_config(profile_home: &Path, cfg: &ApiKeyConfig) -> Result<()> {
    std::fs::create_dir_all(profile_home)?;
    let api_key = cfg.api_key.trim();
    let base_url = if cfg.base_url.trim().is_empty() {
        if api_key.starts_with("sk-kimi-") {
            KIMI_CN_CODING_BASE
        } else {
            "https://api.moonshot.cn/v1"
        }
    } else {
        cfg.base_url.trim()
    };
    let model = if cfg.default_model.trim().is_empty() {
        if is_coding_endpoint(base_url) {
            "kimi-for-coding"
        } else {
            "kimi-k2.5"
        }
    } else {
        cfg.default_model.trim()
    };
    let provider_type = if is_official_kimi_or_moonshot_host(base_url) {
        "kimi"
    } else {
        "openai"
    };
    let base_q = validate_toml_single_line("base_url", base_url)?;
    let key_q = validate_toml_single_line("api_key", api_key)?;
    let model_q = validate_toml_single_line("model", model)?;
    let toml = format!(
        "default_model = \"default\"\n\n[providers.default]\ntype = \"{provider_type}\"\nbase_url = {base_q}\napi_key = {key_q}\n\n[models.default]\nprovider = \"default\"\nmodel = {model_q}\nmax_context_size = 262144\n"
    );
    atomic_write_restricted(&profile_home.join("config.toml"), toml.as_bytes())?;
    Ok(())
}

pub(crate) fn on_profile_saved(acc: &StoredAccount, profile_home: &Path) -> Result<()> {
    if acc.auth_kind == AccountAuthKind::ApiKey {
        if let Some(cfg) = &acc.api_config {
            if !cfg.api_key.trim().is_empty() {
                write_api_key_config(profile_home, cfg)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &[
        "KIMI_API_KEY",
        "KIMI_CODE_BASE_URL",
        "KIMI_BASE_URL",
        "KIMI_CODE_OAUTH_HOST",
        "KIMI_OAUTH_HOST",
    ]
}

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset: Vec<String> = vec![
        "KIMI_API_KEY".into(),
        "KIMI_CODE_BASE_URL".into(),
        "KIMI_BASE_URL".into(),
        "KIMI_CODE_OAUTH_HOST".into(),
        "KIMI_OAUTH_HOST".into(),
    ];
    let dir = mgr.profile_home(&acc.agent, &acc.id);
    let _ = std::fs::create_dir_all(&dir);
    sync_host_skill_links(&mgr.home_dir().join(".kimi-code"), &dir);
    env.insert("KIMI_CODE_HOME".into(), dir.display().to_string());

    if acc.auth_kind == AccountAuthKind::ApiKey {
        if let Some(cfg) = &acc.api_config {
            if !dir.join("config.toml").is_file() && !cfg.api_key.trim().is_empty() {
                let _ = write_api_key_config(&dir, cfg);
            }
            if !cfg.api_key.trim().is_empty() {
                env.insert("KIMI_API_KEY".into(), cfg.api_key.trim().to_string());
            }
            if !cfg.base_url.trim().is_empty() {
                let b = cfg.base_url.trim().to_string();
                if is_coding_endpoint(&b) {
                    env.insert("KIMI_CODE_BASE_URL".into(), b);
                } else {
                    env.insert("KIMI_BASE_URL".into(), b);
                }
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

/// Only report real OAuth credential files as host auth paths (never plain `config.toml`),
/// so machines without credentials never report `logged_in: true`.
pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for sub in [".kimi-code/credentials", ".kimi/credentials"] {
        let d = home_dir.join(sub);
        if let Ok(rd) = std::fs::read_dir(&d) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("json") {
                    let rel = format!("{sub}/{}", entry.file_name().to_string_lossy());
                    out.push((rel, p));
                }
            }
        }
    }
    out
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    let Some((_, base, ident)) = read_home_auth(dir) else {
        return AccountIdentity::default();
    };
    AccountIdentity {
        email: ident.clone(),
        account_key: ident,
        workspace: base,
        plan: None,
    }
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    use base64::Engine;
    for (rel, b64) in &snap.files {
        if !rel.contains("/credentials/") || !rel.ends_with(".json") {
            continue;
        }
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
            if let Ok(raw) = std::str::from_utf8(&bytes) {
                if let Some(cred) = parse_oauth_cred_json(raw, PathBuf::from(rel), None, None) {
                    return AccountIdentity {
                        email: cred.identity.clone(),
                        account_key: cred.identity,
                        workspace: cred.base_url,
                        plan: None,
                    };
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
    let host_new = mgr.home_dir().join(".kimi-code");
    let host_old = mgr.home_dir().join(".kimi");
    let env_key = mgr
        .host_env("KIMI_API_KEY")
        .filter(|s| !s.trim().is_empty());
    let env_matched_acc = env_key.as_deref().and_then(|k| {
        accounts.iter().find(|a| {
            a.auth_kind == AccountAuthKind::ApiKey
                && a.api_config.as_ref().is_some_and(|c| c.api_key.trim() == k.trim())
        })
    });
    let env_api_key_matched_id = env_matched_acc.map(|a| a.id.clone());
    let oauth_cred =
        read_oauth_credentials(&host_new).or_else(|| read_oauth_credentials(&host_old));
    let has_local_oauth = oauth_cred.is_some();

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

    if let Some(oauth) = oauth_cred {
        let ident = AccountIdentity {
            email: oauth.identity.clone(),
            account_key: oauth.identity.clone(),
            workspace: oauth.base_url,
            plan: None,
        };
        let matched = find_matching_account(accounts, &ident, AccountAuthKind::Oauth);
        return ToolNativeStatus {
            logged_in: true,
            auth_method: Some("oauth".into()),
            email: oauth.identity,
            plan: None,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: true,
            detail: None,
            detail_i18n: None,
            actual: None,
        };
    }

    let cfg_key = read_config_api_key(&host_new.join("config.toml"))
        .or_else(|| read_config_api_key(&host_old.join("config.toml")));
    if let Some(k) = cfg_key {
        let matched = accounts
            .iter()
            .find(|a| {
                a.auth_kind == AccountAuthKind::ApiKey
                    && a.api_config.as_ref().is_some_and(|c| c.api_key.trim() == k.trim())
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
    let host_new = mgr.home_dir().join(".kimi-code");
    let host_old = mgr.home_dir().join(".kimi");
    let want_api_key = source == Some("apiKey");
    let want_oauth = source == Some("oauth");

    let env_api_key = mgr
        .host_env("KIMI_API_KEY")
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .map(|k| {
            let b = mgr
                .host_env("KIMI_CODE_BASE_URL")
                .or_else(|| mgr.host_env("KIMI_BASE_URL"))
                .filter(|s| !s.trim().is_empty());
            (k, b)
        });

    let cfg_api_key = || {
        read_config_api_key(&host_new.join("config.toml"))
            .map(|k| (k, read_config_base_url(&host_new.join("config.toml"))))
            .or_else(|| {
                read_config_api_key(&host_old.join("config.toml"))
                    .map(|k| (k, read_config_base_url(&host_old.join("config.toml"))))
            })
    };

    let build_api_key = |(api_key, base_opt): (String, Option<String>)| {
        let base_url = base_opt.unwrap_or_default();
        CapturedAccount {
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
        }
    };

    // Match probe_native_status priority: explicit source=apiKey or KIMI_API_KEY env takes priority.
    if want_api_key {
        if let Some(pair) = env_api_key.or_else(cfg_api_key) {
            return Ok(build_api_key(pair));
        }
        bail!(AppError::unauthorized(
            "account.kimiNotLoggedIn",
            "No Kimi API key found in KIMI_API_KEY or config.toml",
        ));
    }
    if !want_oauth {
        if let Some(pair) = env_api_key {
            return Ok(build_api_key(pair));
        }
    }

    // Real OAuth credentials in `credentials/*.json`.
    let oauth_root = if read_oauth_credentials(&host_new).is_some() {
        Some(host_new.clone())
    } else if read_oauth_credentials(&host_old).is_some() {
        Some(host_old.clone())
    } else {
        None
    };

    if let Some(src_root) = oauth_root {
        let dst = mgr.profile_home(agent, new_id);
        std::fs::create_dir_all(&dst)?;
        for name in ["config.toml", "region"] {
            let p = src_root.join(name);
            if p.is_file() {
                atomic_copy_restricted(&p, &dst.join(name))?;
            }
        }
        let src_creds = src_root.join("credentials");
        if src_creds.is_dir() {
            let dst_creds = dst.join("credentials");
            std::fs::create_dir_all(&dst_creds)?;
            if let Ok(rd) = std::fs::read_dir(&src_creds) {
                for e in rd.flatten() {
                    if e.file_type().is_ok_and(|ft| !ft.is_symlink() && ft.is_file()) {
                        let _ = atomic_copy_restricted(&e.path(), &dst_creds.join(e.file_name()));
                    }
                }
            }
        }
        let ident = parse_profile_dir_identity(&dst);
        return Ok(CapturedAccount {
            auth_kind: AccountAuthKind::Oauth,
            identity: ident,
            api_config: None,
            snapshot: None,
            set_active: false,
        });
    }

    // Fallback (only when source != Some("oauth")): inline API key from host `config.toml`.
    if !want_oauth {
        if let Some(pair) = cfg_api_key() {
            return Ok(build_api_key(pair));
        }
    }

    bail!(AppError::unauthorized(
        "account.kimiNotLoggedIn",
        "Kimi Code is not signed in on this machine; run `kimi login` or use in-app sign-in",
    ))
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

fn host_kimi_home(mgr: &AccountManager) -> PathBuf {
    if let Some(dir) = mgr
        .host_env("KIMI_CODE_HOME")
        .filter(|s| !s.trim().is_empty())
    {
        return expand_against_home(mgr.home_dir(), &dir);
    }
    mgr.home_dir().join(".kimi-code")
}

fn is_normal_rel_ending_with(rel: &Path, external_id: &str) -> bool {
    let mut saw_any = false;
    for c in rel.components() {
        if !matches!(c, std::path::Component::Normal(_)) {
            return false;
        }
        saw_any = true;
    }
    saw_any && rel.file_name().and_then(|s| s.to_str()) == Some(external_id)
}

fn kimi_work_dir_item_matches(item: &Value, hash: &str) -> Option<String> {
    let path = non_empty_str(&item["path"])?;
    if non_empty_str(&item["hash"])
        .or_else(|| non_empty_str(&item["id"]))
        .is_some_and(|h| h.eq_ignore_ascii_case(hash))
    {
        return Some(path.to_string());
    }
    let digest = format!("{:x}", md5::compute(path.as_bytes()));
    if digest.eq_ignore_ascii_case(hash) {
        return Some(path.to_string());
    }
    None
}

/// Merge a matching `work_dirs` entry for `hash` from `<src_root>/kimi.json` into
/// `<dst_root>/kimi.json` atomically so copied hashed-bucket sessions keep their `cwd`.
fn sync_kimi_work_dir(src_root: &Path, dst_root: &Path, hash: &str) -> Result<()> {
    let Ok(src_raw) = std::fs::read_to_string(src_root.join("kimi.json")) else {
        return Ok(());
    };
    let Ok(src_val) = serde_json::from_str::<Value>(&src_raw) else {
        return Ok(());
    };
    let src_wd = &src_val["work_dirs"];
    let matched_array_item = src_wd.as_array().and_then(|arr| {
        arr.iter()
            .find(|item| kimi_work_dir_item_matches(item, hash).is_some())
            .cloned()
    });
    let matched_obj_entry = src_wd
        .as_object()
        .and_then(|obj| {
            obj.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(hash))
                .map(|(k, v)| (k.clone(), v.clone()))
        });
    if matched_array_item.is_none() && matched_obj_entry.is_none() {
        return Ok(());
    }

    let dst_path = dst_root.join("kimi.json");
    let mut dst_val = match std::fs::read_to_string(&dst_path) {
        Ok(raw) if !raw.trim().is_empty() => match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => v,
            _ => return Ok(()),
        },
        _ => json!({}),
    };
    let Some(dst_obj) = dst_val.as_object_mut() else {
        return Ok(());
    };

    let mut changed = false;
    if let Some(item) = matched_array_item {
        let item_path = non_empty_str(&item["path"]).map(str::to_string);
        match dst_obj.get_mut("work_dirs") {
            Some(Value::Array(arr)) => {
                let exists = arr.iter().any(|existing| {
                    kimi_work_dir_item_matches(existing, hash).is_some()
                        || (item_path.is_some()
                            && non_empty_str(&existing["path"]) == item_path.as_deref())
                });
                if !exists {
                    arr.push(item);
                    changed = true;
                }
            }
            Some(Value::Object(map)) => {
                if !map.keys().any(|k| k.eq_ignore_ascii_case(hash)) {
                    map.insert(hash.to_string(), item);
                    changed = true;
                }
            }
            _ => {
                dst_obj.insert("work_dirs".into(), Value::Array(vec![item]));
                changed = true;
            }
        }
    } else if let Some((k, val)) = matched_obj_entry {
        match dst_obj.get_mut("work_dirs") {
            Some(Value::Object(map)) => {
                if !map.keys().any(|ek| ek.eq_ignore_ascii_case(&k)) {
                    map.insert(k, val);
                    changed = true;
                }
            }
            Some(Value::Array(arr)) => {
                if !arr
                    .iter()
                    .any(|existing| kimi_work_dir_item_matches(existing, hash).is_some())
                {
                    if let Some(path) = val
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| non_empty_str(&val["path"]))
                    {
                        arr.push(json!({ "path": path, "hash": k }));
                        changed = true;
                    }
                }
            }
            _ => {
                let mut map = serde_json::Map::new();
                map.insert(k, val);
                dst_obj.insert("work_dirs".into(), Value::Object(map));
                changed = true;
            }
        }
    }

    if changed {
        std::fs::create_dir_all(dst_root)?;
        atomic_write_restricted(&dst_path, serde_json::to_string_pretty(&dst_val)?.as_bytes())?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path, depth: usize) -> Result<bool> {
    if depth > 8 {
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
        Some(p) => super::history::session_dir_from_wire(p),
        None => {
            let mut roots: Vec<PathBuf> = match from_id {
                Some(fid) => vec![mgr.profile_home(&agent, fid).join("sessions")],
                None => vec![
                    host_kimi_home(mgr).join("sessions"),
                    mgr.home_dir().join(".kimi-code").join("sessions"),
                    mgr.home_dir().join(".kimi").join("sessions"),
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

    // Prefer deriving `<ws>/<id>` (or `<id>`) directly from `src_dir.parent()` so
    // `external_id == "sessions"` never drops its workspace hash bucket.
    let (rel, src_kimi_root, bucket_hash): (PathBuf, Option<PathBuf>, Option<String>) =
        if let Some(parent) = src_dir.parent() {
            let parent_name = parent.file_name().and_then(|s| s.to_str());
            let gp = parent.parent();
            let gp_name = gp.and_then(|p| p.file_name()).and_then(|s| s.to_str());
            if gp_name == Some("sessions")
                && parent_name.is_some_and(|ws| !ws.is_empty() && ws != "." && ws != "..")
            {
                let ws = parent_name.unwrap();
                (
                    PathBuf::from(ws).join(external_id),
                    gp.and_then(Path::parent).map(Path::to_path_buf),
                    Some(ws.to_string()),
                )
            } else if parent_name == Some("sessions") {
                (
                    PathBuf::from(external_id),
                    gp.map(Path::to_path_buf),
                    None,
                )
            } else {
                let fallback = crate::accounts::tail_after_dir(&src_dir, "sessions")
                    .filter(|r| is_normal_rel_ending_with(r, external_id))
                    .unwrap_or_else(|| PathBuf::from(external_id));
                (fallback, None, None)
            }
        } else {
            (PathBuf::from(external_id), None, None)
        };
    if !is_normal_rel_ending_with(&rel, external_id) {
        return Ok(false);
    }

    let dst_home = mgr.profile_home(&agent, &to_acc.id);
    let dst_dir = dst_home.join("sessions").join(&rel);
    if src_dir == dst_dir {
        return Ok(true);
    }
    let copied = copy_dir_recursive(&src_dir, &dst_dir, 0)?;
    if copied {
        if let (Some(src_root), Some(hash)) = (src_kimi_root.as_deref(), bucket_hash.as_deref()) {
            let _ = sync_kimi_work_dir(src_root, &dst_home, hash);
        }
    }
    Ok(copied)
}

pub(crate) fn login_command(mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        env_set.push(("KIMI_CODE_HOME".into(), dir.display().to_string()));
    }
    let args = match mode {
        "device-cn" => vec!["login".into(), "--region".into(), "mainland-cn".into()],
        "device-global" => vec!["login".into(), "--region".into(), "global".into()],
        // Relogin: bare `kimi login` preserves the profile's existing region automatically.
        _ => vec!["login".into()],
    };
    LoginCommandSpec {
        args,
        transport: LoginTransport::Piped,
        env_set,
        env_unset: vec![
            "KIMI_API_KEY".into(),
            "KIMI_CODE_BASE_URL".into(),
            "KIMI_BASE_URL".into(),
            "KIMI_CODE_OAUTH_HOST".into(),
            "KIMI_OAUTH_HOST".into(),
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
    let mut out = vec!["config.toml".to_string()];
    if auth_kind == AccountAuthKind::Oauth {
        if profile_home.join("region").is_file() {
            out.push("region".to_string());
        }
        let creds_dir = profile_home.join("credentials");
        if let Ok(rd) = std::fs::read_dir(&creds_dir) {
            let mut names: Vec<String> = rd
                .flatten()
                .filter(|e| e.path().is_file())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|name| !name.contains(['/', '\\']) && name != "." && name != "..")
                .map(|name| format!("credentials/{name}"))
                .collect();
            names.sort();
            out.extend(names);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{test_manager, SaveAccountRequest};

    #[test]
    fn kimi_isolated_home_resolves_oauth_and_api_key() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_manager(tmp.path().join("yi"), tmp.path().join("home"));
        let id = AgentId::builtin(crate::agents::kimi::ID);

        let saved = mgr
            .save(SaveAccountRequest {
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-kimi-test".into(),
                    base_url: KIMI_GLOBAL_CODING_BASE.into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(id.clone())
            })
            .unwrap();
        let resolved = mgr.resolve(&id, Some(&saved.id)).unwrap();
        let home = PathBuf::from(resolved.env.get("KIMI_CODE_HOME").unwrap());
        let toml_text = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(toml_text.contains("type = \"kimi\""));
        assert!(!toml_text.contains("openai_legacy"));
        assert_eq!(
            resolved.env.get("KIMI_CODE_BASE_URL").map(String::as_str),
            Some(KIMI_GLOBAL_CODING_BASE)
        );
    }

    #[test]
    fn section_aware_toml_ignores_unrelated_services_section() {
        let toml = r#"
default_model = "main"

[services.moonshot_search]
base_url = "https://search.example.com"
api_key = "search-secret"

[providers.kimi_code]
type = "kimi"
base_url = "https://api.kimi.ai/coding/v1"
api_key = "sk-kimi-real"

[models.main]
provider = "kimi_code"
model = "kimi-for-coding"
"#;
        let (base, key) = parse_kimi_active_provider(toml);
        assert_eq!(base.as_deref(), Some("https://api.kimi.ai/coding/v1"));
        assert_eq!(key.as_deref(), Some("sk-kimi-real"));
    }

    #[test]
    fn write_api_key_config_rejects_newline_injection_and_uses_valid_provider_types() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = ApiKeyConfig {
            api_key: "sk-test\n[providers.pwn]\nbase_url=\"evil\"".into(),
            ..Default::default()
        };
        assert!(write_api_key_config(tmp.path(), &bad).is_err());

        let proxy = ApiKeyConfig {
            api_key: "sk-proxy".into(),
            base_url: "https://relay.example.com/v1".into(),
            ..Default::default()
        };
        write_api_key_config(tmp.path(), &proxy).unwrap();
        let txt = std::fs::read_to_string(tmp.path().join("config.toml")).unwrap();
        assert!(txt.contains("type = \"openai\""));
        assert!(txt.contains("model = \"kimi-k2.5\""));
    }

    #[test]
    fn toml_parser_handles_array_tables_inline_comments_and_nested_subtables() {
        let toml = r#"
[providers.kimi_code.oauth]
base_url = "https://wrong-nested.example.com"

[providers.kimi_code] # primary provider
base_url = "https://api.kimi.com/coding/v1" # CN coding
api_key = "sk-kimi-123" # secret comment

[[mcp_servers]]
base_url = "https://should-not-overwrite.example.com"
api_key = "sk-wrong"
"#;
        let (base, key) = parse_kimi_active_provider(toml);
        assert_eq!(base.as_deref(), Some("https://api.kimi.com/coding/v1"));
        assert_eq!(key.as_deref(), Some("sk-kimi-123"));
    }

    #[test]
    fn read_oauth_credentials_respects_region_over_alphabetical_order() {
        let tmp = tempfile::tempdir().unwrap();
        let creds = tmp.path().join("credentials");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(
            creds.join("kimi-code-env-deadbeef.json"),
            r#"{"access_token":"tok-global","region":"global"}"#,
        )
        .unwrap();
        std::fs::write(
            creds.join("kimi-code.json"),
            r#"{"access_token":"tok-cn","region":"mainland-cn"}"#,
        )
        .unwrap();

        std::fs::write(tmp.path().join("region"), "mainland-cn\n").unwrap();
        let cn = read_oauth_credentials(tmp.path()).unwrap();
        assert_eq!(cn.access_token, "tok-cn");

        std::fs::write(tmp.path().join("region"), "global\n").unwrap();
        let gl = read_oauth_credentials(tmp.path()).unwrap();
        assert_eq!(gl.access_token, "tok-global");
    }

    #[test]
    fn copy_session_history_syncs_kimi_json_work_dirs_and_respects_custom_home() {
        let tmp = tempfile::tempdir().unwrap();
        let base_dir = tmp.path().join("base");
        let home_dir = tmp.path().join("home");
        let custom_kimi = tmp.path().join("custom-kimi");
        let cwd = "/workspace/my-project";
        let hash = format!("{:x}", md5::compute(cwd.as_bytes()));

        // Place a hashed-bucket session named "sessions" under custom KIMI_CODE_HOME.
        let src_sess = custom_kimi.join("sessions").join(&hash).join("sessions");
        std::fs::create_dir_all(&src_sess).unwrap();
        std::fs::write(src_sess.join("wire.jsonl"), "{\"type\":\"hello\"}\n").unwrap();
        std::fs::write(
            custom_kimi.join("kimi.json"),
            serde_json::to_string(&json!({
                "work_dirs": [{ "path": cwd }]
            }))
            .unwrap(),
        )
        .unwrap();

        let mgr = AccountManager::with_dirs(
            std::sync::Arc::new(crate::agents::AgentRegistry::new(false)),
            base_dir.clone(),
            home_dir.clone(),
        );
        mgr.set_test_env(&[("KIMI_CODE_HOME", custom_kimi.to_str().unwrap())]);
        let dst_acc = StoredAccount {
            id: "acc-dst".into(),
            agent: AgentId::builtin(super::super::ID),
            label: "Dst".into(),
            auth_kind: AccountAuthKind::Oauth,
            allow_auto_failover: true,
            priority: 0,
            identity: AccountIdentity::default(),
            api_config: None,
            updated_at: 0,
        };

        let copied = copy_session_history(&mgr, None, None, &dst_acc, "sessions").unwrap();
        assert!(copied);

        let dst_sess = mgr
            .profile_home(&dst_acc.agent, &dst_acc.id)
            .join("sessions")
            .join(&hash)
            .join("sessions");
        assert!(dst_sess.join("wire.jsonl").is_file());
        assert_eq!(
            super::super::history::read_session_cwd(&dst_sess).as_deref(),
            Some(cwd)
        );

        // Copying an empty source dir must NOT create empty directories in destination.
        let empty_src = custom_kimi.join("sessions").join(&hash).join("empty-sess");
        std::fs::create_dir_all(empty_src.join("nested")).unwrap();
        let copied_empty = copy_session_history(&mgr, None, None, &dst_acc, "empty-sess").unwrap();
        assert!(!copied_empty);
        assert!(!mgr
            .profile_home(&dst_acc.agent, &dst_acc.id)
            .join("sessions")
            .join(&hash)
            .join("empty-sess")
            .exists());
    }
}
