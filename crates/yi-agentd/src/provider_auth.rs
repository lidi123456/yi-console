//! Multi-provider credential management for tools like OpenCode (`opencode auth`) and Pi (`~/.pi/agent/auth.json` + `pi auth`).
//!
//! Credentials remain stored natively in each tool's host storage (`opencode.db` for OpenCode,
//! `~/.pi/agent/auth.json` for Pi) so chat mode, terminal mode, history, usage stats, and direct
//! CLI usage stay in sync. Listing always masks secrets; mutations never expose plaintext keys over list RPCs.

use crate::adapters::acp::opencode::opencode_db_path;
use anyhow::{bail, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use yi_proto::{
    error_codes, AccountLoginUpdate, AppError, DaemonSettings, ProviderAuthField,
    ProviderAuthMethod, ProviderAuthSummary, ProviderCatalogEntry, ProviderCredentialView,
    ToolKind,
};

const MAX_IMPORT_BYTES: usize = 1024 * 1024;
const OPENCODE_CLI_TIMEOUT: Duration = Duration::from_secs(30);
static PI_AUTH_LOCK: Mutex<()> = Mutex::new(());

fn github_enterprise_field() -> ProviderAuthField {
    ProviderAuthField {
        key: "enterpriseUrl".into(),
        label: "GitHub Enterprise domain (optional)".into(),
        placeholder: Some("company.ghe.com".into()),
        default_value: None,
        required: false,
    }
}

fn gitlab_instance_field() -> ProviderAuthField {
    ProviderAuthField {
        key: "instanceUrl".into(),
        label: "GitLab instance URL".into(),
        placeholder: Some("https://gitlab.com".into()),
        default_value: Some("https://gitlab.com".into()),
        required: false,
    }
}

/// Curated catalog of popular OpenCode provider integrations and their verified v2.5+ in-app auth methods.
pub fn opencode_catalog() -> Vec<ProviderCatalogEntry> {
    let key_method = || ProviderAuthMethod {
        id: "key".into(),
        kind: "apiKey".into(),
        label: "API Key".into(),
        fields: vec![],
    };
    let device_method = |id: &str, label: &str, fields: Vec<ProviderAuthField>| ProviderAuthMethod {
        id: id.into(),
        kind: "device".into(),
        label: label.into(),
        fields,
    };
    let oauth_method = |id: &str, label: &str, fields: Vec<ProviderAuthField>| ProviderAuthMethod {
        id: id.into(),
        kind: "oauth".into(),
        label: label.into(),
        fields,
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
            "opencode",
            "OpenCode",
            vec![device_method("device", "OpenCode Device Login", vec![]), key_method()],
            &["OPENCODE_API_KEY"],
        ),
        entry(
            "openai",
            "OpenAI",
            vec![
                device_method("chatgpt-headless", "ChatGPT Device Login", vec![]),
                oauth_method("chatgpt-token-sharing", "Sign in with ChatGPT", vec![]),
                key_method(),
            ],
            &["OPENAI_API_KEY"],
        ),
        entry(
            "github-copilot",
            "GitHub Copilot",
            vec![device_method(
                "device",
                "GitHub Copilot Device Login",
                vec![github_enterprise_field()],
            )],
            &[],
        ),
        entry(
            "google-ai-plan",
            "Google AI Ultra",
            vec![oauth_method("google", "Sign in with Google (AI Ultra)", vec![])],
            &[],
        ),
        entry("anthropic", "Anthropic", vec![key_method()], &["ANTHROPIC_API_KEY"]),
        entry(
            "google",
            "Google Gemini",
            vec![key_method()],
            &["GEMINI_API_KEY", "GOOGLE_GENERATIVE_AI_API_KEY"],
        ),
        entry(
            "xai",
            "xAI / SuperGrok",
            vec![device_method("device", "SuperGrok Device Login", vec![]), key_method()],
            &["XAI_API_KEY"],
        ),
        entry(
            "gitlab",
            "GitLab",
            vec![
                oauth_method("pkce", "GitLab OAuth Sign-in", vec![gitlab_instance_field()]),
                key_method(),
            ],
            &["GITLAB_TOKEN"],
        ),
        entry(
            "poe",
            "Poe",
            vec![oauth_method("browser", "Poe Browser Sign-in", vec![]), key_method()],
            &["POE_API_KEY"],
        ),
        entry("openrouter", "OpenRouter", vec![key_method()], &["OPENROUTER_API_KEY"]),
        entry("deepseek", "DeepSeek", vec![key_method()], &["DEEPSEEK_API_KEY"]),
        entry("groq", "Groq", vec![key_method()], &["GROQ_API_KEY"]),
        entry("mistral", "Mistral", vec![key_method()], &["MISTRAL_API_KEY"]),
        entry("moonshotai", "Moonshot AI", vec![key_method()], &["MOONSHOT_API_KEY"]),
        entry("zai", "Z.AI", vec![key_method()], &["ZAI_API_KEY", "ZHIPU_API_KEY"]),
        entry("alibaba", "Alibaba / Qwen", vec![key_method()], &["DASHSCOPE_API_KEY"]),
        entry("fireworks-ai", "Fireworks AI", vec![key_method()], &["FIREWORKS_API_KEY"]),
        entry("togetherai", "Together AI", vec![key_method()], &["TOGETHER_API_KEY"]),
    ]
}

pub fn pi_agent_dir() -> PathBuf {
    if let Some(dir) = crate::tools::host_env_var("PI_CODING_AGENT_DIR") {
        return crate::paths::expand(&dir);
    }
    crate::paths::home().join(".pi").join("agent")
}

pub fn pi_auth_path() -> PathBuf {
    pi_agent_dir().join("auth.json")
}

/// Curated catalog of popular Pi provider integrations and their verified v1.9+ in-app auth methods.
pub fn pi_catalog() -> Vec<ProviderCatalogEntry> {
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

pub fn provider_display_name_for(tool: ToolKind, provider_id: &str) -> String {
    let catalog = match tool {
        ToolKind::Pi => pi_catalog(),
        _ => opencode_catalog(),
    };
    for c in catalog {
        if c.id.eq_ignore_ascii_case(provider_id) {
            return c.name;
        }
    }
    provider_id
        .split(['-', '_'])
        .filter(|s| !s.is_empty())
        .map(|part| {
            let mut chs = part.chars();
            match chs.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chs.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn provider_display_name(provider_id: &str) -> String {
    provider_display_name_for(ToolKind::Opencode, provider_id)
}

/// Mask an API key for display without leaking secret material.
pub fn mask_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "****".into();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// Validate a provider/credential/method identifier passed as a CLI positional argument.
/// Strictly allows safe ASCII identifier characters so Windows `cmd /c` wrappers cannot interpret metacharacters.
pub fn validate_cli_token(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    let valid_char = |c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/' | '@')
    };
    if s.is_empty() || s.len() > 128 || s.starts_with('-') || !s.chars().all(valid_char) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.invalidProviderParam",
            format!("Invalid {field}"),
        )
        .param("field", field));
    }
    Ok(s.to_string())
}

/// Validate an optional form answer value (such as a GitHub Enterprise domain or GitLab URL)
/// passed to `opencode auth login --answer key=value` or Pi PTY stdin.
/// Rejects whitespace, leading `-`, control characters, and Windows `cmd.exe` metacharacters.
pub fn validate_provider_answer_value(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    let valid_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/');
    if s.len() > 256 || s.starts_with('-') || !s.chars().all(valid_char) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.invalidProviderParam",
            format!("Invalid {field}"),
        )
        .param("field", field));
    }
    Ok(s.to_string())
}

fn ensure_supported_tool(tool: ToolKind) -> Result<()> {
    if !tool.supports_provider_auth() {
        bail!(AppError::unsupported(
            "account.providerAuthUnsupported",
            format!("Provider credential management is not supported for {}", tool.as_str()),
        )
        .param("tool", tool.as_str()));
    }
    Ok(())
}

/// Read stored OpenCode credentials from a specific SQLite database path (read-only).
pub fn read_opencode_credentials(db_path: &Path) -> Vec<ProviderCredentialView> {
    if !db_path.is_file() {
        return vec![];
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(con) = Connection::open_with_flags(db_path, flags) else {
        return vec![];
    };
    let _ = con.busy_timeout(Duration::from_millis(500));
    let has_table: bool = con
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'credential' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !has_table {
        return vec![];
    }
    let Ok(mut stmt) = con.prepare(
        "SELECT id, integration_id, label, value, method_id, COALESCE(active, 0), COALESCE(time_updated, 0) \
         FROM credential \
         ORDER BY integration_id ASC, COALESCE(active, 0) DESC, COALESCE(time_updated, 0) DESC, id ASC",
    ) else {
        return vec![];
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
        ))
    }) else {
        return vec![];
    };
    let mut out = Vec::new();
    for (id, integ, label, raw_val, method_id, active_i, updated_at) in rows.flatten() {
        let Some(provider_id) = integ.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let parsed = serde_json::from_str::<Value>(&raw_val).ok();
        let auth_type = parsed
            .as_ref()
            .and_then(|v| v["type"].as_str())
            .unwrap_or("unknown")
            .to_string();
        let key_preview = if auth_type == "key" {
            parsed
                .as_ref()
                .and_then(|v| v["key"].as_str())
                .filter(|k| !k.trim().is_empty())
                .map(mask_key)
        } else {
            None
        };
        let provider_name = provider_display_name(&provider_id);
        let clean_label = if label.trim().is_empty() {
            provider_name.clone()
        } else {
            label.trim().to_string()
        };
        out.push(ProviderCredentialView {
            id,
            provider_id,
            provider_name,
            label: clean_label,
            auth_type,
            method_id: method_id.filter(|s| !s.trim().is_empty()),
            active: active_i != 0,
            key_preview,
            updated_at,
        });
    }
    out
}

/// Active OAuth credential read strictly host-side for quota probing (never exposed over RPC).
#[derive(Debug, Clone)]
pub struct ActiveOAuthToken {
    pub access: String,
    pub account_id: Option<String>,
}

/// Read the active OAuth access token for a specific OpenCode provider from `opencode.db` (read-only).
/// Only inspects active credentials (`active != 0`) so switching to an API key never falls back to an inactive OAuth token.
pub fn read_active_oauth_token(db_path: &Path, provider_id: &str) -> Option<ActiveOAuthToken> {
    if !db_path.is_file() {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = Connection::open_with_flags(db_path, flags).ok()?;
    let _ = con.busy_timeout(Duration::from_millis(500));
    let mut stmt = con
        .prepare(
            "SELECT value FROM credential \
             WHERE lower(integration_id) = lower(?1) AND COALESCE(active, 0) != 0 \
             ORDER BY COALESCE(time_updated, 0) DESC, id ASC \
             LIMIT 1",
        )
        .ok()?;
    let raw_val = stmt.query_row([provider_id], |r| r.get::<_, String>(0)).ok()?;
    let v = serde_json::from_str::<Value>(&raw_val).ok()?;
    if v["type"].as_str() != Some("oauth") {
        return None;
    }
    let access = v["access"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
    let account_id = v["metadata"]["accountId"]
        .as_str()
        .or_else(|| v["metadata"]["account_id"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(ActiveOAuthToken {
        access: access.to_string(),
        account_id,
    })
}

/// Detected host environment variables recognized by OpenCode providers.
pub fn opencode_detected_env_vars() -> Vec<String> {
    let catalog = opencode_catalog();
    detected_opencode_env_vars(&catalog)
}

/// Detected host environment variables recognized by Pi providers.
pub fn pi_detected_env_vars() -> Vec<String> {
    let catalog = pi_catalog();
    detected_opencode_env_vars(&catalog)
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

/// Wait timeout for acquiring Pi's `<auth.json>.lock` directory lock.
const PI_AUTH_LOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// Stale lock threshold exceeding Pi's `proper-lockfile` `stale: 30000` (15s heartbeat).
const PI_AUTH_LOCK_STALE_AFTER: Duration = Duration::from_secs(35);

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
    let content = format!("{}\n", serde_json::to_string_pretty(&Value::Object(map.clone()))?);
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
pub fn read_pi_credentials(auth_path: &Path) -> Vec<ProviderCredentialView> {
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
        let provider_name = provider_display_name_for(ToolKind::Pi, provider_id);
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

/// Summary `(credential_count, active_providers_label)` for Pi from a specific `auth.json` file.
pub fn pi_tool_summary_from_file(auth_path: &Path) -> (usize, Option<String>) {
    let creds = read_pi_credentials(auth_path);
    if creds.is_empty() {
        return (0, None);
    }
    let names: Vec<String> = creds.iter().map(|c| c.provider_name.clone()).collect();
    let label = match names.len() {
        0 => None,
        1 => Some(names[0].clone()),
        2 => Some(format!("{}, {}", names[0], names[1])),
        n => Some(format!("{}, {} +{}", names[0], names[1], n - 2)),
    };
    (creds.len(), label)
}

/// Read an active ChatGPT/Codex OAuth credential from Pi's `auth.json` (`openai-codex` only).
/// Pi's `openai` browser OAuth issues a direct `api.openai.com/v1` token without `chatgpt_account_id`,
/// so only `openai-codex` is valid against `chatgpt.com/backend-api/wham/usage`.
/// Returns `(provider_id, token, expires_ms)`. Strictly host-side; never returned over RPC.
pub fn read_pi_chatgpt_oauth(auth_path: &Path) -> Option<(String, ActiveOAuthToken, i64)> {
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

/// Summary `(credential_count, active_providers_label)` for any multi-provider tool on `hello` / `tools.detect`.
pub fn tool_summary(tool: ToolKind) -> (usize, Option<String>) {
    match tool {
        ToolKind::Opencode => opencode_tool_summary(),
        ToolKind::Pi => pi_tool_summary_from_file(&pi_auth_path()),
        _ => (0, None),
    }
}

/// Summary `(credential_count, active_providers_label)` for `ToolInfo` on `hello` / `tools.detect`.
pub fn opencode_tool_summary_from_db(db_path: &Path) -> (usize, Option<String>) {
    let creds = read_opencode_credentials(db_path);
    if creds.is_empty() {
        return (0, None);
    }
    let mut names: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for c in creds.iter().filter(|c| c.active).chain(creds.iter()) {
        let key = c.provider_id.to_ascii_lowercase();
        if seen.insert(key) {
            names.push(c.provider_name.clone());
        }
    }
    let label = match names.len() {
        0 => None,
        1 => Some(names[0].clone()),
        2 => Some(format!("{}, {}", names[0], names[1])),
        n => Some(format!("{}, {} +{}", names[0], names[1], n - 2)),
    };
    (creds.len(), label)
}

pub fn opencode_tool_summary() -> (usize, Option<String>) {
    let Some(db) = opencode_db_path() else {
        return (0, None);
    };
    opencode_tool_summary_from_db(&db)
}

fn detected_opencode_env_vars(catalog: &[ProviderCatalogEntry]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in catalog {
        for var in &entry.env_vars {
            if seen.insert(var.clone()) && crate::tools::host_env_var(var).is_some() {
                out.push(var.clone());
            }
        }
    }
    out
}

pub fn list(tool: ToolKind, logins: Vec<AccountLoginUpdate>) -> Result<ProviderAuthSummary> {
    ensure_supported_tool(tool)?;
    match tool {
        ToolKind::Opencode => {
            let catalog = opencode_catalog();
            let detected_env_vars = detected_opencode_env_vars(&catalog);
            let credentials = opencode_db_path()
                .map(|db| read_opencode_credentials(&db))
                .unwrap_or_default();
            Ok(ProviderAuthSummary {
                tool,
                credentials,
                catalog,
                detected_env_vars,
                logins,
            })
        }
        ToolKind::Pi => {
            let catalog = pi_catalog();
            let detected_env_vars = detected_opencode_env_vars(&catalog);
            let credentials = read_pi_credentials(&pi_auth_path());
            Ok(ProviderAuthSummary {
                tool,
                credentials,
                catalog,
                detected_env_vars,
                logins,
            })
        }
        _ => unreachable!(),
    }
}

fn resolve_opencode(settings: &DaemonSettings) -> Result<std::path::PathBuf> {
    crate::tools::resolve(ToolKind::Opencode, settings).ok_or_else(|| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "account.executableNotFound",
            "Executable for opencode not found",
        )
        .param("tool", "opencode")
        .into()
    })
}

fn run_opencode_cli(program: &Path, args: &[&str], stdin_data: Option<&[u8]>) -> Result<String> {
    let args_owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let mut cmd = crate::adapters::std_command(program, &args_owned);
    crate::proctree::prepare_std(&mut cmd);
    cmd.stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| {
        AppError::i18n(
            "process.spawnFailed",
            format!("Failed to start opencode: {e}"),
        )
        .param("program", "opencode")
        .param("cause", e.to_string())
    })?;
    let tree = crate::proctree::Tree::attach_std(&child);

    // Pump stdin, stdout, and stderr concurrently so large import bundles cannot deadlock pipe buffers.
    let stdin_handle = match (stdin_data, child.stdin.take()) {
        (Some(bytes), Some(mut sin)) => {
            let owned = bytes.to_vec();
            Some(std::thread::spawn(move || {
                let _ = sin.write_all(&owned);
            }))
        }
        _ => None,
    };
    let stdout_handle = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + OPENCODE_CLI_TIMEOUT;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None if Instant::now() >= deadline => {
                tree.kill();
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                let msg = "Timed out waiting for opencode auth command".to_string();
                bail!(AppError::i18n("account.providerCliFailed", msg.clone()).param("cause", msg));
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
    if !status.success() {
        let msg = strip_ansi_simple(&stderr)
            .lines()
            .rev()
            .chain(strip_ansi_simple(&stdout).lines().rev())
            .map(str::trim)
            .find(|l| !l.is_empty() && !matches!(*l, "│" | "└" | "┌" | "└  Failed"))
            .unwrap_or("opencode auth command failed")
            .trim_start_matches(['■', '◇', '●', '│', ' '])
            .to_string();
        bail!(AppError::i18n("account.providerCliFailed", msg.clone()).param("cause", msg));
    }
    Ok(stdout)
}

fn strip_ansi_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// Validate a raw JSON bundle before importing into OpenCode.
pub fn validate_import_bundle(bundle: &str) -> Result<(String, usize)> {
    if bundle.len() > MAX_IMPORT_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerImportTooLarge",
            "Credential bundle exceeds maximum allowed size",
        ));
    }
    let val: Value = serde_json::from_str(bundle).map_err(|_| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerInvalidBundle",
            "Invalid OpenCode credentials JSON (expected a JSON array exported by opencode auth export)",
        )
    })?;
    let Some(arr) = val.as_array() else {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerInvalidBundle",
            "Invalid OpenCode credentials JSON (expected a JSON array exported by opencode auth export)",
        ));
    };
    if arr.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerImportEmpty",
            "Credential bundle contains no entries",
        ));
    }
    for item in arr {
        let Some(id) = item["id"].as_str() else {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.providerInvalidBundle",
                "Invalid OpenCode credentials JSON (each entry requires id, integrationID, and value)",
            ));
        };
        let Some(integration_id) = item["integrationID"].as_str() else {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.providerInvalidBundle",
                "Invalid OpenCode credentials JSON (each entry requires id, integrationID, and value)",
            ));
        };
        if !item.is_object() || !item["value"].is_object() {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.providerInvalidBundle",
                "Invalid OpenCode credentials JSON (each entry requires id, integrationID, and value)",
            ));
        }
        validate_cli_token(id, "credentialId")?;
        validate_cli_token(integration_id, "providerId")?;
    }
    Ok((serde_json::to_string(&val)?, arr.len()))
}

/// Validate a raw Pi `auth.json` bundle (JSON object mapping provider IDs to `api_key` or `oauth` entries).
pub fn validate_pi_import_bundle(bundle: &str) -> Result<Map<String, Value>> {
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

pub fn save_key(
    tool: ToolKind,
    settings: &DaemonSettings,
    provider_id: &str,
    api_key: &str,
    label: Option<&str>,
    active: bool,
) -> Result<()> {
    ensure_supported_tool(tool)?;
    let pid = validate_cli_token(provider_id, "providerId")?;
    let key = api_key.trim();
    if key.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.apiKeyRequired",
            "API key is required",
        ));
    }
    if tool == ToolKind::Pi {
        let _guard = PI_AUTH_LOCK.lock().unwrap();
        let path = pi_auth_path();
        let _dir_lock = acquire_pi_auth_lock(&path)?;
        let mut map = read_pi_auth_map(&path)?;
        let mut entry = Map::new();
        entry.insert("type".into(), json!("api_key"));
        entry.insert("key".into(), json!(key));
        // Preserve any provider-specific `env` map already attached to an existing api_key entry.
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
        return Ok(());
    }
    let prog = resolve_opencode(settings)?;
    let cred_id = format!("cred_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let clean_label = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} API Key", provider_display_name(&pid)));
    let payload = json!([{
        "id": cred_id,
        "integrationID": pid,
        "label": clean_label,
        "active": active,
        "value": {
            "type": "key",
            "key": key,
        }
    }]);
    let bytes = serde_json::to_vec(&payload)?;
    run_opencode_cli(&prog, &["auth", "import"], Some(&bytes))?;
    if active {
        // Ensure OpenCode marks the newly saved credential as the single active one for this provider.
        run_opencode_cli(&prog, &["auth", "switch", &pid, &cred_id], None)?;
    }
    Ok(())
}

pub fn switch_credential(
    tool: ToolKind,
    settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    ensure_supported_tool(tool)?;
    let pid = validate_cli_token(provider_id, "providerId")?;
    let cid = validate_cli_token(credential_id, "credentialId")?;
    if tool == ToolKind::Pi {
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
        return Ok(());
    }
    let prog = resolve_opencode(settings)?;
    run_opencode_cli(&prog, &["auth", "switch", &pid, &cid], None)?;
    Ok(())
}

pub fn remove_credential(
    tool: ToolKind,
    settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    ensure_supported_tool(tool)?;
    let pid = validate_cli_token(provider_id, "providerId")?;
    let cid = validate_cli_token(credential_id, "credentialId")?;
    if tool == ToolKind::Pi {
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
        return Ok(());
    }
    let prog = resolve_opencode(settings)?;
    run_opencode_cli(&prog, &["auth", "logout", &pid, &cid], None)?;
    Ok(())
}

pub fn export_credentials(
    tool: ToolKind,
    settings: &DaemonSettings,
    provider_id: Option<&str>,
) -> Result<String> {
    ensure_supported_tool(tool)?;
    if tool == ToolKind::Pi {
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
        return Ok(serde_json::to_string_pretty(&Value::Object(out))?);
    }
    let prog = resolve_opencode(settings)?;
    let stdout = if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = validate_cli_token(pid, "providerId")?;
        run_opencode_cli(&prog, &["auth", "export", &clean], None)?
    } else {
        run_opencode_cli(&prog, &["auth", "export"], None)?
    };
    let parsed: Value = serde_json::from_str(stdout.trim()).map_err(|_| {
        AppError::i18n(
            "account.providerExportInvalid",
            "opencode auth export returned unexpected output",
        )
    })?;
    Ok(serde_json::to_string_pretty(&parsed)?)
}

pub fn import_credentials(tool: ToolKind, settings: &DaemonSettings, bundle: &str) -> Result<usize> {
    ensure_supported_tool(tool)?;
    if tool == ToolKind::Pi {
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
        return Ok(count);
    }
    let (normalized, count) = validate_import_bundle(bundle)?;
    let prog = resolve_opencode(settings)?;
    run_opencode_cli(&prog, &["auth", "import"], Some(normalized.as_bytes()))?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_api_keys_safely() {
        assert_eq!(mask_key("short"), "****");
        assert_eq!(mask_key("12345678"), "****");
        assert_eq!(mask_key("sk-proj-abcdef123456"), "sk-p…3456");
    }

    #[test]
    fn validates_cli_tokens_against_flag_and_shell_injection() {
        assert_eq!(validate_cli_token("openai", "providerId").unwrap(), "openai");
        assert_eq!(
            validate_cli_token("github-copilot", "providerId").unwrap(),
            "github-copilot"
        );
        assert_eq!(
            validate_cli_token("org.acme/model:v1@us", "providerId").unwrap(),
            "org.acme/model:v1@us"
        );
        for bad in [
            "",
            "--standalone",
            "foo bar",
            "foo\nbar",
            "openai&calc",
            "a|b",
            "a>out",
            "a<in",
            "a^b",
            "%PATH%",
            "cred\"1",
            "a!b",
            "a(b)",
            "a;b",
            "a`id`",
            "a$b",
            "a\\b",
        ] {
            assert!(validate_cli_token(bad, "providerId").is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn reads_opencode_credentials_and_builds_summary_without_leaking_secrets() {
        let dir = std::env::temp_dir().join(format!("yi-oc-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let con = Connection::open(&db).unwrap();
        con.execute_batch(
            r#"
            CREATE TABLE credential (
                id TEXT PRIMARY KEY,
                integration_id TEXT,
                label TEXT NOT NULL,
                value TEXT NOT NULL,
                connector_id TEXT,
                method_id TEXT,
                active INTEGER,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            );
            INSERT INTO credential VALUES ('c1', 'openai', 'Work OpenAI', '{"type":"key","key":"sk-super-secret-9999"}', NULL, 'key', 1, 1000, 2000);
            INSERT INTO credential VALUES ('c2', 'openai', 'ChatGPT Plus', '{"type":"oauth","access":"tok_abc","metadata":{"accountId":"acct_1"}}', NULL, 'chatgpt-headless', 0, 1000, 1500);
            INSERT INTO credential VALUES ('c3', 'anthropic', 'Claude Key', '{"type":"key","key":"sk-ant-1234567890"}', NULL, 'key', 1, 1000, 1800);
            INSERT INTO credential VALUES ('c4', 'deepseek', 'DeepSeek', '{"type":"key","key":"ds-1234567890"}', NULL, 'key', 1, 1000, 1700);
            "#,
        )
        .unwrap();
        drop(con);

        let creds = read_opencode_credentials(&db);
        assert_eq!(creds.len(), 4);
        let c1 = creds.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!(c1.provider_id, "openai");
        assert_eq!(c1.provider_name, "OpenAI");
        assert_eq!(c1.auth_type, "key");
        assert!(c1.active);
        assert_eq!(c1.key_preview.as_deref(), Some("sk-s…9999"));
        assert!(!c1.key_preview.as_deref().unwrap().contains("secret"));

        let c2 = creds.iter().find(|c| c.id == "c2").unwrap();
        assert_eq!(c2.auth_type, "oauth");
        assert!(!c2.active);
        assert!(c2.key_preview.is_none());

        // Active openai credential is an API key; inactive OAuth credential must NOT be returned.
        assert!(read_active_oauth_token(&db, "openai").is_none());

        // Activating the OAuth credential exposes its token for quota probing.
        let con = Connection::open(&db).unwrap();
        con.execute_batch("UPDATE credential SET active = 0 WHERE id = 'c1'; UPDATE credential SET active = 1 WHERE id = 'c2';")
            .unwrap();
        drop(con);
        let oauth = read_active_oauth_token(&db, "openai").unwrap();
        assert_eq!(oauth.access, "tok_abc");
        assert_eq!(oauth.account_id.as_deref(), Some("acct_1"));

        let (cnt, lbl) = opencode_tool_summary_from_db(&db);
        assert_eq!(cnt, 4);
        assert_eq!(lbl.as_deref(), Some("Anthropic, DeepSeek +1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_import_bundle_format() {
        assert!(validate_import_bundle("not json").is_err());
        assert!(validate_import_bundle("{}").is_err());
        assert!(validate_import_bundle("[]").is_err());
        assert!(validate_import_bundle(r#"[{"id":"c1"}]"#).is_err());
        assert!(validate_import_bundle(
            r#"[{"id":"c1&calc","integrationID":"openai","label":"Bad","active":true,"value":{"type":"key","key":"sk-1"}}]"#,
        )
        .is_err());
        assert!(validate_import_bundle(
            r#"[{"id":"c1","integrationID":"openai|calc","label":"Bad","active":true,"value":{"type":"key","key":"sk-1"}}]"#,
        )
        .is_err());
        let (norm, n) = validate_import_bundle(
            r#"[{"id":"c1","integrationID":"openai","label":"Test","active":true,"value":{"type":"key","key":"sk-1234567890"}}]"#,
        )
        .unwrap();
        assert_eq!(n, 1);
        assert!(norm.contains("integrationID"));
    }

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

        // ChatGPT OAuth lookup only matches openai-codex (Pi's openai OAuth targets api.openai.com/v1, not wham/usage)
        let (pid, tok, exp) = read_pi_chatgpt_oauth(&auth).unwrap();
        assert_eq!(pid, "openai-codex");
        assert_eq!(tok.access, "tok_codex_secret");
        assert_eq!(tok.account_id.as_deref(), Some("acct_pi_1"));
        assert_eq!(exp, 1999999999000_i64);

        // When only `openai` OAuth exists (no `openai-codex`), read_pi_chatgpt_oauth returns None instead of triggering 401
        let oai_only = dir.join("auth-openai-only.json");
        let mut m2 = Map::new();
        m2.insert(
            "openai".into(),
            json!({"type": "oauth", "access": "tok_api_v1_only", "refresh": "r", "expires": 1999999999000_i64}),
        );
        write_pi_auth_atomic(&oai_only, &m2).unwrap();
        assert!(read_pi_chatgpt_oauth(&oai_only).is_none());

        // Non-object JSON in auth.json must fail explicitly instead of silently returning an empty map
        let bad_arr = dir.join("auth-array.json");
        std::fs::write(&bad_arr, "[]").unwrap();
        assert!(read_pi_auth_map(&bad_arr).is_err());
        let bad_null = dir.join("auth-null.json");
        std::fs::write(&bad_null, "null").unwrap();
        assert!(read_pi_auth_map(&bad_null).is_err());

        // Validate Pi catalog uses Pi v1.9.1's real Moonshot ID (`moonshotai`)
        let cat = pi_catalog();
        assert!(cat.iter().any(|c| c.id == "moonshotai"));
        assert!(!cat.iter().any(|c| c.id == "moonshot"));

        // Validate Pi import bundle rules (reject arrays, bad keys, cmd metachars, invalid entry types)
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

        // 1. Live lock held under PI_AUTH_LOCK_STALE_AFTER is not stolen and times out cleanly.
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

        // 2. Stale empty lock directory is cleaned up and acquired.
        std::fs::create_dir(&lock_dir).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        let reacquired =
            acquire_pi_auth_lock_with(&auth, Duration::from_millis(200), Duration::from_millis(5))
                .expect("stale empty lock should be removed and reacquired");
        assert!(lock_dir.is_dir());
        drop(reacquired);
        assert!(!lock_dir.exists());

        // 3. Stale unremovable lock (non-empty directory) must not spin forever; it must time out
        //    and surface the removal error.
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
    fn catalogs_cover_all_inapp_oauth_without_terminal_fallback_and_validate_answers() {
        assert_eq!(validate_provider_answer_value("", "enterpriseUrl").unwrap(), "");
        assert_eq!(
            validate_provider_answer_value("company.ghe.com", "enterpriseUrl").unwrap(),
            "company.ghe.com"
        );
        assert_eq!(
            validate_provider_answer_value("https://gitlab.corp.internal:8443", "instanceUrl").unwrap(),
            "https://gitlab.corp.internal:8443"
        );
        for bad in ["-evil", "a&calc", "a|b", "a b", "a\"b", "a%PATH%", "a\nb"] {
            assert!(
                validate_provider_answer_value(bad, "enterpriseUrl").is_err(),
                "expected rejection for {bad:?}"
            );
        }

        let oc = opencode_catalog();
        assert!(
            oc.iter().all(|c| c.methods.iter().all(|m| m.kind != "terminal")),
            "OpenCode built-in catalog should not require terminal-only login"
        );
        let oc_copilot = oc.iter().find(|c| c.id == "github-copilot").unwrap();
        assert_eq!(oc_copilot.methods[0].kind, "device");
        assert!(oc_copilot.methods[0].fields.iter().any(|f| f.key == "enterpriseUrl"));
        let oc_oai = oc.iter().find(|c| c.id == "openai").unwrap();
        assert!(oc_oai.methods.iter().any(|m| m.id == "chatgpt-headless" && m.kind == "device"));
        assert!(oc_oai.methods.iter().any(|m| m.id == "chatgpt-token-sharing" && m.kind == "oauth"));
        assert!(oc.iter().any(|c| c.id == "google-ai-plan" && c.methods.iter().any(|m| m.kind == "oauth")));
        assert!(oc.iter().any(|c| c.id == "xai" && c.methods.iter().any(|m| m.kind == "device")));
        assert!(oc.iter().any(|c| c.id == "gitlab" && c.methods.iter().any(|m| m.id == "pkce" && m.kind == "oauth")));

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
