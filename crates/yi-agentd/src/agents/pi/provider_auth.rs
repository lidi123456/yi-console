//! Pi multi-provider credential storage (`~/.pi/agent/auth.json` + `pi auth login`) and login hooks.

use crate::provider_auth::{
    detected_env_vars_from_catalog, format_provider_names_label, mask_key,
    provider_display_name_in_catalog, validate_cli_token, ActiveOAuthToken, LoginOutputAction,
    ProviderLoginLaunch, MAX_IMPORT_BYTES,
};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use yi_proto::{
    error_codes, AccountLoginUpdate, AgentId, AppError, DaemonSettings,
    ProviderAuthField, ProviderAuthMethod, ProviderAuthSummary, ProviderAuthUiHints,
    ProviderCatalogEntry, ProviderCredentialView, ToolKind,
};

static PI_AUTH_LOCK: Mutex<()> = Mutex::new(());

/// Wait timeout for acquiring Pi's `<auth.json>.lock` directory lock.
const PI_AUTH_LOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// Stale lock threshold exceeding Pi's `proper-lockfile` `stale: 30000` (15s heartbeat).
const PI_AUTH_LOCK_STALE_AFTER: Duration = Duration::from_secs(35);

fn github_enterprise_field() -> ProviderAuthField {
    ProviderAuthField {
        key: "enterpriseUrl".into(),
        label: "GitHub Enterprise domain (optional)".into(),
        placeholder: Some("company.ghe.com".into()),
        default_value: None,
        required: false,
    }
}

pub(crate) fn pi_agent_dir() -> PathBuf {
    if let Some(dir) = crate::tools::host_env_var("PI_CODING_AGENT_DIR") {
        return crate::paths::expand(&dir);
    }
    crate::paths::home().join(".pi").join("agent")
}

pub(crate) fn pi_auth_path() -> PathBuf {
    pi_agent_dir().join("auth.json")
}

/// Curated catalog of popular Pi provider integrations and their verified v1.9+ in-app auth methods.
pub(crate) fn pi_catalog() -> Vec<ProviderCatalogEntry> {
    let key_method = || ProviderAuthMethod {
        id: "key".into(),
        kind: "apiKey".into(),
        label: "API Key".into(),
        fields: vec![],
    };
    let device_method = |label: &str| ProviderAuthMethod {
        id: "no-browser".into(),
        kind: "device".into(),
        label: label.into(),
        fields: vec![],
    };
    let oauth_method = |label: &str| ProviderAuthMethod {
        id: "no-browser".into(),
        kind: "oauth".into(),
        label: label.into(),
        fields: vec![],
    };
    let entry = |id: &str, name: &str, methods: Vec<ProviderAuthMethod>, env_vars: &[&str]| {
        ProviderCatalogEntry {
            id: id.into(),
            name: name.into(),
            methods,
            env_vars: env_vars.iter().map(|s| (*s).to_string()).collect(),
        }
    };
    vec![
        entry(
            "openai-codex",
            "OpenAI Codex (ChatGPT)",
            vec![device_method("ChatGPT Codex Device Login")],
            &[],
        ),
        entry(
            "openai",
            "OpenAI",
            vec![oauth_method("ChatGPT Browser / Paste Login"), key_method()],
            &["OPENAI_API_KEY"],
        ),
        entry(
            "anthropic",
            "Anthropic",
            vec![oauth_method("Claude Pro/Max Sign-in"), key_method()],
            &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_OAUTH_TOKEN"],
        ),
        entry(
            "github-copilot",
            "GitHub Copilot",
            vec![ProviderAuthMethod {
                id: "no-browser".into(),
                kind: "device".into(),
                label: "GitHub Copilot Device Login".into(),
                fields: vec![github_enterprise_field()],
            }],
            &["COPILOT_GITHUB_TOKEN"],
        ),
        entry(
            "google-ai-ultra",
            "Google AI Ultra",
            vec![oauth_method("Google AI Ultra Sign-in")],
            &[],
        ),
        entry("google", "Google Gemini", vec![key_method()], &["GEMINI_API_KEY"]),
        entry(
            "openrouter",
            "OpenRouter",
            vec![oauth_method("OpenRouter Sign-in"), key_method()],
            &["OPENROUTER_API_KEY"],
        ),
        entry("deepseek", "DeepSeek", vec![key_method()], &["DEEPSEEK_API_KEY"]),
        entry(
            "xai",
            "xAI / SuperGrok",
            vec![device_method("SuperGrok / X Device Login"), key_method()],
            &["XAI_API_KEY"],
        ),
        entry(
            "kimi-coding",
            "Kimi Code",
            vec![device_method("Kimi Code Device Login"), key_method()],
            &["KIMI_API_KEY"],
        ),
        entry(
            "meta",
            "Meta Muse",
            vec![device_method("Meta Device Login"), key_method()],
            &["META_API_KEY"],
        ),
        entry(
            "radius",
            "Radius",
            vec![device_method("Radius Device Login"), key_method()],
            &["RADIUS_API_KEY"],
        ),
        entry("opencode-go", "OpenCode Go", vec![key_method()], &["OPENCODE_API_KEY"]),
        entry("zai", "Z.AI (Global)", vec![key_method()], &["ZAI_API_KEY"]),
        entry("zai-coding-cn", "Z.AI (China)", vec![key_method()], &["ZAI_CODING_CN_API_KEY"]),
        entry("moonshotai", "Moonshot AI", vec![key_method()], &["MOONSHOT_API_KEY"]),
        entry("moonshotai-cn", "Moonshot AI (China)", vec![key_method()], &["MOONSHOT_API_KEY"]),
        entry("minimax", "MiniMax", vec![key_method()], &["MINIMAX_API_KEY", "MINIMAX_CN_API_KEY"]),
        entry(
            "qwen-token-plan",
            "Qwen Token Plan",
            vec![key_method()],
            &[
                "QWEN_TOKEN_PLAN_TEAM_API_KEY",
                "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY",
                "QWEN_TOKEN_PLAN_TEAM_CN_API_KEY",
                "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY",
            ],
        ),
        entry("groq", "Groq", vec![key_method()], &["GROQ_API_KEY"]),
        entry("mistral", "Mistral", vec![key_method()], &["MISTRAL_API_KEY"]),
        entry("fireworks", "Fireworks AI", vec![key_method()], &["FIREWORKS_API_KEY"]),
        entry("together", "Together AI", vec![key_method()], &["TOGETHER_API_KEY"]),
        entry("nvidia", "NVIDIA NIM", vec![key_method()], &["NVIDIA_API_KEY"]),
    ]
}

fn provider_display_name(provider_id: &str) -> String {
    provider_display_name_in_catalog(&pi_catalog(), provider_id)
}

pub(crate) fn pi_detected_env_vars() -> Vec<String> {
    detected_env_vars_from_catalog(&pi_catalog())
}

fn err_pi_invalid_bundle(msg: impl Into<String>) -> AppError {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "account.piInvalidAuthBundle",
        msg.into(),
    )
}

fn read_pi_auth_map(auth_path: &Path) -> Result<Map<String, Value>> {
    if !auth_path.is_file() {
        return Ok(Map::new());
    }
    let raw = std::fs::read_to_string(auth_path)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    let v: Value = serde_json::from_str(trimmed)
        .map_err(|e| err_pi_invalid_bundle(format!("Failed to parse Pi auth.json: {e}")))?;
    let Some(obj) = v.as_object() else {
        bail!(err_pi_invalid_bundle(
            "Invalid Pi auth.json format (expected a JSON object mapping provider IDs to credential entries)",
        ));
    };
    Ok(obj.clone())
}

/// Cross-process directory lock at `<auth_path>.lock`, matching Pi's `proper-lockfile` protocol.
struct PiAuthDirLock {
    lock_dir: PathBuf,
}

impl Drop for PiAuthDirLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.lock_dir);
    }
}

fn acquire_pi_auth_lock(auth_path: &Path) -> Result<PiAuthDirLock> {
    acquire_pi_auth_lock_with(auth_path, PI_AUTH_LOCK_TIMEOUT, PI_AUTH_LOCK_STALE_AFTER)
}

fn acquire_pi_auth_lock_with(
    auth_path: &Path,
    timeout: Duration,
    stale_after: Duration,
) -> Result<PiAuthDirLock> {
    if let Some(parent) = auth_path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let lock_dir = PathBuf::from(format!("{}.lock", auth_path.display()));
    let deadline = Instant::now() + timeout;
    let mut last_remove_err: Option<std::io::Error> = None;
    loop {
        match std::fs::create_dir(&lock_dir) {
            Ok(()) => return Ok(PiAuthDirLock { lock_dir }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let is_stale = std::fs::metadata(&lock_dir)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= stale_after);
                if is_stale {
                    match std::fs::remove_dir(&lock_dir) {
                        Ok(()) => {
                            last_remove_err = None;
                            if Instant::now() < deadline {
                                continue;
                            }
                        }
                        Err(rem_err) if rem_err.kind() == std::io::ErrorKind::NotFound => {
                            last_remove_err = None;
                            if Instant::now() < deadline {
                                continue;
                            }
                        }
                        Err(rem_err) => {
                            last_remove_err = Some(rem_err);
                        }
                    }
                }
                if Instant::now() >= deadline {
                    let cause = match last_remove_err {
                        Some(rem_err) => format!(
                            "Timed out waiting for Pi auth.json lock (failed to remove stale lock: {rem_err})"
                        ),
                        None => "Timed out waiting for Pi auth.json lock".to_string(),
                    };
                    bail!(AppError::i18n("account.providerCliFailed", cause.clone())
                        .param("cause", cause));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn write_pi_auth_atomic(auth_path: &Path, map: &Map<String, Value>) -> Result<()> {
    if let Some(parent) = auth_path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let content = format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(map.clone()))?
    );
    let tmp = auth_path.with_file_name(format!(
        ".auth.json.tmp.{}",
        uuid::Uuid::new_v4().simple()
    ));
    let write_res: std::io::Result<()> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    crate::util::restrict_file(&tmp);
    if let Err(e) = std::fs::rename(&tmp, auth_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    crate::util::restrict_file(auth_path);
    Ok(())
}

/// Read stored Pi credentials from `auth.json` with secrets masked.
pub(crate) fn read_pi_credentials(auth_path: &Path) -> Vec<ProviderCredentialView> {
    let Ok(map) = read_pi_auth_map(auth_path) else {
        return vec![];
    };
    let updated_at = std::fs::metadata(auth_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    let mut out = Vec::new();
    for provider_id in keys {
        let Some(val) = map.get(provider_id).and_then(Value::as_object) else {
            continue;
        };
        let raw_type = val.get("type").and_then(Value::as_str).unwrap_or("unknown");
        let auth_type = match raw_type {
            "api_key" => "key".to_string(),
            other => other.to_string(),
        };
        let key_preview = if raw_type == "api_key" {
            val.get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|k| {
                    if k.starts_with('!') {
                        "!cmd".to_string()
                    } else {
                        mask_key(k)
                    }
                })
        } else {
            None
        };
        let provider_name = provider_display_name(provider_id);
        let label = if raw_type == "oauth" {
            format!("{provider_name} OAuth")
        } else if key_preview.as_deref() == Some("!cmd") {
            format!("{provider_name} Command Key")
        } else {
            format!("{provider_name} API Key")
        };
        out.push(ProviderCredentialView {
            id: provider_id.clone(),
            provider_id: provider_id.clone(),
            provider_name,
            label,
            auth_type,
            method_id: None,
            active: true,
            key_preview,
            updated_at,
        });
    }
    out
}

pub(crate) fn pi_tool_summary_from_file(auth_path: &Path) -> (usize, Option<String>) {
    let creds = read_pi_credentials(auth_path);
    if creds.is_empty() {
        return (0, None);
    }
    let names: Vec<String> = creds.iter().map(|c| c.provider_name.clone()).collect();
    (creds.len(), format_provider_names_label(&names))
}

pub(crate) fn summary_counts() -> (usize, Option<String>) {
    pi_tool_summary_from_file(&pi_auth_path())
}

/// Read an active ChatGPT/Codex OAuth credential from Pi's `auth.json` (`openai-codex` only).
/// Returns `(provider_id, token, expires_ms)`. Strictly host-side; never returned over RPC.
pub(crate) fn read_pi_chatgpt_oauth(auth_path: &Path) -> Option<(String, ActiveOAuthToken, i64)> {
    let map = read_pi_auth_map(auth_path).ok()?;
    let pid = "openai-codex";
    let v = map.get(pid).and_then(Value::as_object)?;
    if v.get("type").and_then(Value::as_str) != Some("oauth") {
        return None;
    }
    let access = v
        .get("access")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let account_id = v
        .get("accountId")
        .or_else(|| v.get("account_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires = v
        .get("expires")
        .and_then(|e| e.as_i64().or_else(|| e.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    Some((
        pid.to_string(),
        ActiveOAuthToken {
            access: access.to_string(),
            account_id,
        },
        expires,
    ))
}

pub(crate) fn validate_pi_import_bundle(bundle: &str) -> Result<Map<String, Value>> {
    if bundle.len() > MAX_IMPORT_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerImportTooLarge",
            "Credential bundle exceeds maximum allowed size",
        ));
    }
    let val: Value = serde_json::from_str(bundle).map_err(|_| {
        err_pi_invalid_bundle(
            "Invalid Pi auth.json bundle (expected a JSON object mapping provider IDs to credential objects)",
        )
    })?;
    let Some(obj) = val.as_object() else {
        bail!(err_pi_invalid_bundle(
            "Invalid Pi auth.json bundle (expected a JSON object mapping provider IDs to credential objects)",
        ));
    };
    if obj.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerImportEmpty",
            "Credential bundle contains no entries",
        ));
    }
    let mut normalized = Map::new();
    for (k, v) in obj {
        let pid = validate_cli_token(k, "providerId")?;
        let Some(entry) = v.as_object() else {
            bail!(err_pi_invalid_bundle(
                "Invalid Pi auth.json bundle (each provider value must be a credential object)",
            ));
        };
        let valid_entry = match entry.get("type").and_then(Value::as_str) {
            Some("api_key") => entry
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
            Some("oauth") => entry
                .get("access")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
            _ => false,
        };
        if !valid_entry {
            bail!(err_pi_invalid_bundle(
                "Invalid Pi auth.json bundle (each entry requires type \"api_key\" with key or \"oauth\" with access)",
            ));
        }
        normalized.insert(pid, v.clone());
    }
    Ok(normalized)
}

pub(crate) fn list(logins: Vec<AccountLoginUpdate>) -> Result<ProviderAuthSummary> {
    let catalog = pi_catalog();
    let detected_env_vars = detected_env_vars_from_catalog(&catalog);
    let credentials = read_pi_credentials(&pi_auth_path());
    Ok(ProviderAuthSummary {
        agent: Some(AgentId::builtin(crate::agents::pi::ID)),
        tool: ToolKind::Pi,
        credentials,
        catalog,
        detected_env_vars,
        logins,
        ui_hints: Some(ProviderAuthUiHints {
            empty_desc_key: Some("providerEmptyDescPi".into()),
            import_placeholder_key: Some("providerImportPlaceholderPi".into()),
            cli_login_command: Some("pi auth login {provider}".into()),
        }),
    })
}

pub(crate) fn save_key(
    _settings: &DaemonSettings,
    provider_id: &str,
    api_key: &str,
    _label: Option<&str>,
    _active: bool,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    let key = api_key.trim();
    if key.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.apiKeyRequired",
            "API key is required",
        ));
    }
    let _guard = PI_AUTH_LOCK.lock().unwrap();
    let path = pi_auth_path();
    let _dir_lock = acquire_pi_auth_lock(&path)?;
    let mut map = read_pi_auth_map(&path)?;
    let mut entry = Map::new();
    entry.insert("type".into(), json!("api_key"));
    entry.insert("key".into(), json!(key));
    if let Some(env_obj) = map
        .get(&pid)
        .and_then(Value::as_object)
        .filter(|o| o.get("type").and_then(Value::as_str) == Some("api_key"))
        .and_then(|o| o.get("env"))
        .filter(|v| v.is_object())
        .cloned()
    {
        entry.insert("env".into(), env_obj);
    }
    map.insert(pid, Value::Object(entry));
    write_pi_auth_atomic(&path, &map)?;
    Ok(())
}

pub(crate) fn switch_credential(
    _settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    let _cid = validate_cli_token(credential_id, "credentialId")?;
    let _guard = PI_AUTH_LOCK.lock().unwrap();
    let map = read_pi_auth_map(&pi_auth_path())?;
    if !map.contains_key(&pid) {
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.notFound",
            format!("Credential {pid} not found"),
        )
        .param("id", pid));
    }
    Ok(())
}

pub(crate) fn remove_credential(
    _settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    let _cid = validate_cli_token(credential_id, "credentialId")?;
    let _guard = PI_AUTH_LOCK.lock().unwrap();
    let path = pi_auth_path();
    let _dir_lock = acquire_pi_auth_lock(&path)?;
    let mut map = read_pi_auth_map(&path)?;
    if map.remove(&pid).is_none() {
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.notFound",
            format!("Credential {pid} not found"),
        )
        .param("id", pid));
    }
    write_pi_auth_atomic(&path, &map)?;
    Ok(())
}

pub(crate) fn export_credentials(
    _settings: &DaemonSettings,
    provider_id: Option<&str>,
) -> Result<String> {
    let _guard = PI_AUTH_LOCK.lock().unwrap();
    let map = read_pi_auth_map(&pi_auth_path())?;
    let out = if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = validate_cli_token(pid, "providerId")?;
        let mut single = Map::new();
        if let Some(v) = map.get(&clean) {
            single.insert(clean, v.clone());
        }
        single
    } else {
        map
    };
    Ok(serde_json::to_string_pretty(&Value::Object(out))?)
}

pub(crate) fn import_credentials(_settings: &DaemonSettings, bundle: &str) -> Result<usize> {
    let incoming = validate_pi_import_bundle(bundle)?;
    let count = incoming.len();
    let _guard = PI_AUTH_LOCK.lock().unwrap();
    let path = pi_auth_path();
    let _dir_lock = acquire_pi_auth_lock(&path)?;
    let mut map = read_pi_auth_map(&path)?;
    for (k, v) in incoming {
        map.insert(k, v);
    }
    write_pi_auth_atomic(&path, &map)?;
    Ok(count)
}

fn normalize_pi_enterprise_domain(raw: &str) -> String {
    let s = raw.trim();
    let without_scheme = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(crate) fn prepare_login(
    provider_id: &str,
    _method: &str,
    answers: &BTreeMap<String, String>,
) -> Result<ProviderLoginLaunch> {
    let auto_answers = if provider_id == "github-copilot" {
        let domain = answers
            .get("enterpriseUrl")
            .map(|s| normalize_pi_enterprise_domain(s))
            .unwrap_or_default();
        vec![("github enterprise url/domain".into(), domain)]
    } else {
        Vec::new()
    };
    Ok(ProviderLoginLaunch {
        args: vec![
            "auth".into(),
            "login".into(),
            provider_id.into(),
            "--no-browser".into(),
        ],
        auto_answers,
        ..Default::default()
    })
}

pub(crate) fn inspect_login_line(_clean: &str, low: &str, has_code: bool) -> LoginOutputAction {
    // Pi device-code notices say "Open <url> and enter code: <code>" (not a stdin prompt);
    // only genuine manual code / callback-URL paste prompts request stdin input.
    let needs_manual_input = if !has_code {
        Some(
            low.contains("paste")
                || low.contains("redirect url")
                || low.contains("callback url"),
        )
    } else {
        Some(false)
    };
    LoginOutputAction {
        input_error: None,
        needs_manual_input,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_writes_and_validates_pi_auth_json_without_leaking_secrets() {
        let dir = std::env::temp_dir().join(format!("yi-pi-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = dir.join("auth.json");
        let mut map = Map::new();
        map.insert(
            "anthropic".into(),
            json!({"type": "api_key", "key": "sk-ant-super-secret-8888"}),
        );
        map.insert(
            "deepseek".into(),
            json!({"type": "api_key", "key": "!security find-generic-password -ws deepseek"}),
        );
        map.insert(
            "openai".into(),
            json!({"type": "api_key", "key": "sk-openai-12345678"}),
        );
        map.insert(
            "openai-codex".into(),
            json!({"type": "oauth", "access": "tok_codex_secret", "refresh": "ref", "expires": 1999999999000_i64, "accountId": "acct_pi_1"}),
        );
        write_pi_auth_atomic(&auth, &map).unwrap();

        let creds = read_pi_credentials(&auth);
        assert_eq!(creds.len(), 4);
        let ant = creds.iter().find(|c| c.provider_id == "anthropic").unwrap();
        assert_eq!(ant.auth_type, "key");
        assert_eq!(ant.key_preview.as_deref(), Some("sk-a…8888"));
        assert!(!ant.key_preview.as_deref().unwrap().contains("secret"));

        let ds = creds.iter().find(|c| c.provider_id == "deepseek").unwrap();
        assert_eq!(ds.key_preview.as_deref(), Some("!cmd"));
        assert!(!ds.label.contains("find-generic-password"));

        let codex = creds.iter().find(|c| c.provider_id == "openai-codex").unwrap();
        assert_eq!(codex.auth_type, "oauth");
        assert!(codex.key_preview.is_none());

        let (cnt, lbl) = pi_tool_summary_from_file(&auth);
        assert_eq!(cnt, 4);
        assert_eq!(lbl.as_deref(), Some("Anthropic, DeepSeek +2"));

        let (pid, tok, exp) = read_pi_chatgpt_oauth(&auth).unwrap();
        assert_eq!(pid, "openai-codex");
        assert_eq!(tok.access, "tok_codex_secret");
        assert_eq!(tok.account_id.as_deref(), Some("acct_pi_1"));
        assert_eq!(exp, 1999999999000_i64);

        let oai_only = dir.join("auth-openai-only.json");
        let mut m2 = Map::new();
        m2.insert(
            "openai".into(),
            json!({"type": "oauth", "access": "tok_api_v1_only", "refresh": "r", "expires": 1999999999000_i64}),
        );
        write_pi_auth_atomic(&oai_only, &m2).unwrap();
        assert!(read_pi_chatgpt_oauth(&oai_only).is_none());

        let bad_arr = dir.join("auth-array.json");
        std::fs::write(&bad_arr, "[]").unwrap();
        assert!(read_pi_auth_map(&bad_arr).is_err());
        let bad_null = dir.join("auth-null.json");
        std::fs::write(&bad_null, "null").unwrap();
        assert!(read_pi_auth_map(&bad_null).is_err());

        let cat = pi_catalog();
        assert!(cat.iter().any(|c| c.id == "moonshotai"));
        assert!(!cat.iter().any(|c| c.id == "moonshot"));

        assert!(validate_pi_import_bundle("[]").is_err());
        assert!(validate_pi_import_bundle("{}").is_err());
        assert!(validate_pi_import_bundle(r#"{"openai&calc":{"type":"api_key","key":"sk-1"}}"#).is_err());
        assert!(validate_pi_import_bundle(r#"{"openai":{"type":"api_key","key":""}}"#).is_err());
        assert!(validate_pi_import_bundle(r#"{"openai":{"type":"unknown"}}"#).is_err());
        let parsed = validate_pi_import_bundle(
            r#"{"anthropic":{"type":"api_key","key":"sk-ant-1234567890"},"openai-codex":{"type":"oauth","access":"tok_1"}}"#,
        )
        .unwrap();
        assert_eq!(parsed.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_auth_dir_lock_handles_stale_and_unremovable_locks() {
        assert!(
            PI_AUTH_LOCK_STALE_AFTER > Duration::from_secs(30),
            "stale threshold must exceed Pi's proper-lockfile 30s stale window"
        );

        let dir = std::env::temp_dir().join(format!("yi-pi-lock-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = dir.join("auth.json");
        let lock_dir = PathBuf::from(format!("{}.lock", auth.display()));

        let held = acquire_pi_auth_lock(&auth).unwrap();
        assert!(lock_dir.is_dir());
        let live_err =
            acquire_pi_auth_lock_with(&auth, Duration::from_millis(80), PI_AUTH_LOCK_STALE_AFTER)
                .err()
                .expect("should time out while live lock is held");
        assert!(live_err.to_string().contains("Timed out waiting for Pi auth.json lock"));
        assert!(lock_dir.is_dir(), "live lock must remain intact");
        drop(held);
        assert!(!lock_dir.exists(), "dropping guard must release lock directory");

        std::fs::create_dir(&lock_dir).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        let reacquired =
            acquire_pi_auth_lock_with(&auth, Duration::from_millis(200), Duration::from_millis(5))
                .expect("stale empty lock should be removed and reacquired");
        assert!(lock_dir.is_dir());
        drop(reacquired);
        assert!(!lock_dir.exists());

        std::fs::create_dir(&lock_dir).unwrap();
        std::fs::write(lock_dir.join("blocker"), b"x").unwrap();
        std::thread::sleep(Duration::from_millis(25));
        let start = Instant::now();
        let err =
            acquire_pi_auth_lock_with(&auth, Duration::from_millis(120), Duration::from_millis(5))
                .err()
                .expect("unremovable stale lock must fail after deadline");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "must respect timeout instead of spinning indefinitely"
        );
        assert!(
            err.to_string().contains("failed to remove stale lock"),
            "error should include stale removal failure, got: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_catalog_covers_inapp_oauth_without_terminal_fallback() {
        let pi = pi_catalog();
        assert!(
            pi.iter().all(|c| c.methods.iter().all(|m| m.kind != "terminal")),
            "Pi built-in catalog should not require terminal-only login"
        );
        let pi_copilot = pi.iter().find(|c| c.id == "github-copilot").unwrap();
        assert_eq!(pi_copilot.methods[0].kind, "device");
        assert!(pi_copilot.methods[0].fields.iter().any(|f| f.key == "enterpriseUrl"));
        assert!(pi.iter().any(|c| c.id == "anthropic" && c.methods.iter().any(|m| m.kind == "oauth")));
        assert!(pi.iter().any(|c| c.id == "openrouter" && c.methods.iter().any(|m| m.kind == "oauth")));
    }
}
