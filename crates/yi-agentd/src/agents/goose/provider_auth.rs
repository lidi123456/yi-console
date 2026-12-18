//! Goose multi-provider credential storage (`config.yaml` + `secrets.yaml` + managed multi-key vault)
//! implementing `AgentProviderAuth`.

use crate::agents::common::chatgpt_wham::decode_jwt_chatgpt_claims;
use crate::agents::common::non_empty_str;
use crate::provider_auth::{
    detected_env_vars_from_catalog, format_provider_names_label, mask_key,
    provider_display_name_in_catalog, validate_cli_token, ActiveOAuthToken, LoginOutputAction,
    LoginPtyReply, ProviderLoginLaunch, MAX_IMPORT_BYTES,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use yi_proto::{
    error_codes, AccountLoginUpdate, AgentId, AppError, DaemonSettings, ProviderAuthField,
    ProviderAuthMethod, ProviderAuthSummary, ProviderAuthUiHints, ProviderCatalogEntry,
    ProviderCredentialView,
};

static GOOSE_AUTH_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn goose_config_dir() -> PathBuf {
    if let Some(root) = crate::tools::host_env_var("GOOSE_PATH_ROOT") {
        if !root.trim().is_empty() {
            return crate::paths::expand(&root).join("config");
        }
    }
    if let Some(dir) = crate::tools::host_env_var("GOOSE_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return crate::paths::expand(&dir);
        }
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = crate::tools::host_env_var("APPDATA") {
            if !appdata.trim().is_empty() {
                return PathBuf::from(appdata).join("Block").join("goose").join("config");
            }
        }
        return crate::paths::home()
            .join("AppData")
            .join("Roaming")
            .join("Block")
            .join("goose")
            .join("config");
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = crate::tools::host_env_var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("goose");
            }
        }
        crate::paths::home().join(".config").join("goose")
    }
}

pub(crate) fn goose_config_path() -> PathBuf {
    goose_config_dir().join("config.yaml")
}

pub(crate) fn goose_secrets_path() -> PathBuf {
    goose_config_dir().join("secrets.yaml")
}

fn goose_vault_path() -> PathBuf {
    crate::paths::base_dir()
        .join("provider_auth")
        .join(super::ID)
        .join("credentials.json")
}

/// True only when `secrets.yaml` exists and holds at least one non-empty secret key.
/// Prevents an empty or deleted `secrets.yaml` from forcing `GOOSE_DISABLE_KEYRING=true`.
pub(crate) fn has_file_secrets() -> bool {
    has_file_secrets_at(&goose_secrets_path())
}

pub(crate) fn has_file_secrets_at(path: &Path) -> bool {
    !read_yaml_file(path).is_empty()
}

/// True when `secrets.yaml` holds file secrets (or on headless Linux without a D-Bus keyring)
/// and neither the launch `env` nor the host environment explicitly set `GOOSE_DISABLE_KEYRING`.
pub(crate) fn should_disable_keyring(env: &BTreeMap<String, String>) -> bool {
    if env.contains_key("GOOSE_DISABLE_KEYRING")
        || crate::tools::host_env_var("GOOSE_DISABLE_KEYRING").is_some()
    {
        return false;
    }
    if has_file_secrets() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return true;
        }
    }
    false
}

fn ensure_restricted_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn databricks_host_field() -> ProviderAuthField {
    ProviderAuthField {
        key: "host".into(),
        label: "Workspace Host URL".into(),
        placeholder: Some("https://adb-xxxx.azuredatabricks.net".into()),
        default_value: None,
        required: true,
    }
}

/// Curated catalog of Goose 1.63 built-in providers (OAuth subscriptions first, then API keys).
pub(crate) fn goose_catalog() -> Vec<ProviderCatalogEntry> {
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
            "chatgpt_codex",
            "ChatGPT Codex",
            vec![oauth_method(
                "oauth",
                "Sign in with ChatGPT (Plus / Pro)",
                vec![],
            )],
            &["CHATGPT_CODEX_TOKEN"],
        ),
        entry(
            "github_copilot",
            "GitHub Copilot",
            vec![
                device_method("device", "GitHub Copilot Device Login", vec![]),
                key_method(),
            ],
            &["GITHUB_COPILOT_TOKEN", "COPILOT_GITHUB_TOKEN"],
        ),
        entry(
            "kimi_code",
            "Kimi Code",
            vec![
                device_method("device", "Kimi Code Device Login", vec![]),
                key_method(),
            ],
            &["KIMI_CODE_TOKEN"],
        ),
        entry(
            "xai_oauth",
            "xAI (SuperGrok)",
            vec![oauth_method(
                "oauth",
                "Sign in with xAI (SuperGrok)",
                vec![],
            )],
            &["XAI_OAUTH_TOKEN"],
        ),
        entry(
            "gemini_oauth",
            "Google Gemini (OAuth)",
            vec![oauth_method(
                "oauth",
                "Sign in with Google (Gemini OAuth)",
                vec![],
            )],
            &["GEMINI_OAUTH_TOKEN"],
        ),
        entry(
            "databricks",
            "Databricks",
            vec![
                oauth_method(
                    "oauth",
                    "Databricks OAuth Sign-in",
                    vec![databricks_host_field()],
                ),
                key_method(),
            ],
            &["DATABRICKS_TOKEN"],
        ),
        entry("anthropic", "Anthropic", vec![key_method()], &["ANTHROPIC_API_KEY"]),
        entry("openai", "OpenAI", vec![key_method()], &["OPENAI_API_KEY"]),
        entry(
            "google",
            "Google Gemini",
            vec![key_method()],
            &["GOOGLE_API_KEY", "GEMINI_API_KEY"],
        ),
        entry(
            "openrouter",
            "OpenRouter",
            vec![key_method()],
            &["OPENROUTER_API_KEY"],
        ),
        entry("xai", "xAI (Grok)", vec![key_method()], &["XAI_API_KEY"]),
        entry("groq", "Groq", vec![key_method()], &["GROQ_API_KEY"]),
        entry("litellm", "LiteLLM", vec![key_method()], &["LITELLM_API_KEY"]),
        entry(
            "azure_openai",
            "Azure OpenAI",
            vec![key_method()],
            &["AZURE_OPENAI_API_KEY"],
        ),
    ]
}

pub(crate) fn primary_secret_key(provider_id: &str) -> String {
    for e in goose_catalog() {
        if e.id == provider_id {
            if let Some(k) = e.env_vars.first() {
                return k.clone();
            }
        }
    }
    let clean: String = provider_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect();
    format!("{clean}_API_KEY")
}

/// All secret env keys (primary + legacy aliases) associated with `provider_id`.
fn all_secret_keys(provider_id: &str) -> Vec<String> {
    for e in goose_catalog() {
        if e.id == provider_id && !e.env_vars.is_empty() {
            return e.env_vars;
        }
    }
    vec![primary_secret_key(provider_id)]
}

fn default_model_for_provider(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "anthropic" => Some("claude-sonnet-4-20250514"),
        "openai" => Some("gpt-4o"),
        "chatgpt_codex" => Some("gpt-5.4"),
        "google" | "gemini_oauth" => Some("gemini-2.5-pro"),
        "openrouter" => Some("anthropic/claude-sonnet-4"),
        "xai" | "xai_oauth" => Some("grok-3"),
        "kimi_code" => Some("kimi-for-coding"),
        "groq" => Some("llama-3.3-70b-versatile"),
        "github_copilot" => Some("gpt-4o"),
        _ => None,
    }
}

fn provider_display_name(provider_id: &str) -> String {
    provider_display_name_in_catalog(&goose_catalog(), provider_id)
}

pub(crate) fn goose_detected_env_vars() -> Vec<String> {
    detected_env_vars_from_catalog(&goose_catalog())
}

// ---------- Hardened dependency-free flat YAML read/write for `config.yaml` and `secrets.yaml` ----------

fn parse_yaml_key(raw: &str) -> Option<String> {
    let k = raw.trim();
    if k.is_empty() {
        return None;
    }
    if let Some(inner) = k.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(unescape_double_quoted(inner));
    }
    if let Some(inner) = k.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.replace("''", "'"));
    }
    Some(k.to_string())
}

fn unescape_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('0') => out.push('\0'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                if let Ok(b) = u8::from_str_radix(&hex, 16) {
                    out.push(b as char);
                } else {
                    out.push_str("\\x");
                    out.push_str(&hex);
                }
            }
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                } else {
                    out.push_str("\\u");
                    out.push_str(&hex);
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn parse_yaml_scalar_value(raw_val: &str) -> Option<String> {
    let val = raw_val.trim();
    if val.is_empty() {
        return None;
    }
    if let Some(rest) = val.strip_prefix('"') {
        // Scan to the closing unescaped double quote; ignore any trailing `#` comment after it.
        let mut escaped = false;
        let mut end = None;
        for (i, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end = Some(i);
                break;
            }
        }
        let inner = end.map(|i| &rest[..i]).unwrap_or(rest);
        let decoded = unescape_double_quoted(inner);
        return (!decoded.is_empty()).then_some(decoded);
    }
    if let Some(rest) = val.strip_prefix('\'') {
        // Single-quoted YAML scalar: `''` encodes a literal `'`.
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    break;
                }
            } else {
                out.push(c);
            }
        }
        return (!out.is_empty()).then_some(out);
    }
    // Unquoted scalar: strip inline `#` comment preceded by whitespace (or starting with `#`).
    let mut cut = val.len();
    let bytes = val.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            cut = i;
            break;
        }
    }
    let clean = val[..cut].trim();
    if clean.is_empty()
        || clean == "~"
        || clean.eq_ignore_ascii_case("null")
        || matches!(clean, "|" | ">" | "|-" | ">-" | "|+" | ">+")
    {
        return None;
    }
    Some(clean.to_string())
}

pub(crate) fn parse_flat_yaml(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || line.starts_with(' ')
            || line.starts_with('\t')
        {
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let Some(key) = parse_yaml_key(k) else {
            continue;
        };
        let Some(val) = parse_yaml_scalar_value(v) else {
            continue;
        };
        map.insert(key, val);
    }
    map
}

fn is_yaml_reserved_scalar(val: &str) -> bool {
    let low = val.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "true"
            | "false"
            | "null"
            | "~"
            | "yes"
            | "no"
            | "on"
            | "off"
            | ".nan"
            | ".inf"
            | "+.inf"
            | "-.inf"
    ) {
        return true;
    }
    val.parse::<i64>().is_ok()
        || val.parse::<f64>().is_ok()
        || low.starts_with("0x")
        || low.starts_with("0o")
        || low.starts_with("0b")
}

fn yaml_scalar(val: &str, force_quote: bool) -> String {
    let has_indicator_or_ctrl = val.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ':' | '#'
                    | '"'
                    | '\''
                    | '\\'
                    | '&'
                    | '*'
                    | '!'
                    | '|'
                    | '>'
                    | '%'
                    | '@'
                    | '`'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | ','
                    | '?'
            )
    });
    let starts_with_dash = val.starts_with('-');
    let needs_quotes = force_quote
        || val.is_empty()
        || has_indicator_or_ctrl
        || starts_with_dash
        || val.starts_with(' ')
        || val.ends_with(' ')
        || val.starts_with('\t')
        || val.ends_with('\t')
        || is_yaml_reserved_scalar(val);
    if !needs_quotes {
        return val.to_string();
    }
    let mut escaped = String::with_capacity(val.len() + 2);
    escaped.push('"');
    for c in val.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\0' => escaped.push_str("\\0"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xFF {
                    escaped.push_str(&format!("\\x{code:02X}"));
                } else {
                    escaped.push_str(&format!("\\u{code:04X}"));
                }
            }
            c => escaped.push(c),
        }
    }
    escaped.push('"');
    escaped
}

fn validate_secret_value(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.apiKeyRequired",
            "API key is required",
        ));
    }
    if trimmed.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.invalidProviderParam",
            "API key must not contain newline or NUL characters",
        )
        .param("field", "apiKey"));
    }
    Ok(trimmed.to_string())
}

fn yaml_rhs_starts_multiline_block(rhs: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut end = rhs.len();
    for (i, ch) in rhs.char_indices() {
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
                '#' if i == 0 || rhs[..i].ends_with([' ', '\t']) => {
                    end = i;
                    break;
                }
                _ => {}
            }
        }
    }
    let stripped = rhs[..end].trim();
    if stripped.is_empty() {
        return true;
    }
    if let Some(rest) = stripped.strip_prefix('|').or_else(|| stripped.strip_prefix('>')) {
        return rest.chars().all(|c| matches!(c, '+' | '-' | '0'..='9'));
    }
    false
}

/// Update or remove top-level flat keys in a YAML file while preserving comments, blank lines,
/// and nested blocks. Handles multiline block values with column-0 comments inside, preserves
/// paragraph blank lines after single-line keys, and deduplicates repeated top-level keys.
pub(crate) fn update_flat_yaml_file(
    path: &Path,
    updates: &[(&str, Option<&str>)],
    force_quote: bool,
    remove_if_empty: bool,
) -> Result<()> {
    let exists = path.is_file();
    if !exists && updates.iter().all(|(_, v)| v.is_none()) {
        return Ok(());
    }
    let existing = if exists {
        std::fs::read_to_string(path).unwrap_or_default()
    } else {
        String::new()
    };
    let mut lines: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut skipping_continuation = false;
    let mut pending_trivia: Vec<String> = Vec::new();

    for line in existing.lines() {
        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        let trimmed = line.trim();
        if skipping_continuation {
            if trimmed.is_empty() || (!is_indented && trimmed.starts_with('#')) {
                pending_trivia.push(line.to_string());
                continue;
            }
            if is_indented {
                pending_trivia.clear();
                continue;
            }
            skipping_continuation = false;
            lines.append(&mut pending_trivia);
        }
        let top_kv = if !trimmed.is_empty() && !trimmed.starts_with('#') && !is_indented {
            trimmed
                .split_once(':')
                .and_then(|(k, rhs)| parse_yaml_key(k).map(|key| (key, rhs)))
        } else {
            None
        };
        if let Some((k, rhs)) = top_kv {
            if let Some((_, new_val)) = updates.iter().find(|(uk, _)| *uk == k) {
                skipping_continuation = yaml_rhs_starts_multiline_block(rhs);
                pending_trivia.clear();
                if seen.insert(k.clone()) {
                    if let Some(v) = new_val {
                        lines.push(format!("{k}: {}", yaml_scalar(v, force_quote)));
                    }
                }
                continue;
            }
        }
        lines.push(line.to_string());
    }
    if !pending_trivia.is_empty() {
        lines.append(&mut pending_trivia);
    }

    for (k, new_val) in updates {
        if !seen.contains(*k) {
            if let Some(v) = new_val {
                lines.push(format!("{k}: {}", yaml_scalar(v, force_quote)));
            }
        }
    }

    let mut content = lines.join("\n");
    if remove_if_empty && content.trim().is_empty() {
        if exists {
            let _ = std::fs::remove_file(path);
        }
        return Ok(());
    }
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if let Some(parent) = path.parent() {
        ensure_restricted_dir(parent)?;
    }
    crate::accounts::atomic_write_restricted(path, content.as_bytes())
}

// ---------- Multi-credential vault synced with Goose `secrets.yaml` & `config.yaml` ----------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct GooseVault {
    entries: Vec<GooseVaultEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GooseVaultEntry {
    id: String,
    provider_id: String,
    label: String,
    api_key: String,
    active: bool,
    updated_at: i64,
}

fn read_vault(path: &Path) -> Result<GooseVault> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str::<GooseVault>(&s)
            .with_context(|| format!("Failed to parse Goose credential vault {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GooseVault::default()),
        Err(e) => Err(e).with_context(|| {
            format!("Failed to read Goose credential vault {}", path.display())
        }),
    }
}

fn write_vault(path: &Path, vault: &GooseVault) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_restricted_dir(parent)?;
    }
    let raw = serde_json::to_string_pretty(vault)?;
    crate::accounts::atomic_write_restricted(path, format!("{raw}\n").as_bytes())
}

fn read_yaml_file(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| parse_flat_yaml(&s))
        .unwrap_or_default()
}

/// Resolve a secret key from Goose's `secrets.yaml` first, then host environment variables.
pub(crate) fn read_secret_value(key: &str) -> Option<String> {
    let secrets = read_yaml_file(&goose_secrets_path());
    if let Some(v) = secrets.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return Some(v.to_string());
    }
    crate::tools::host_env_var(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn config_active_provider(cfg: &BTreeMap<String, String>) -> Option<&str> {
    cfg.get("active_provider")
        .or_else(|| cfg.get("GOOSE_PROVIDER"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

pub(crate) fn active_provider_name() -> Option<String> {
    if let Some(p) = crate::tools::host_env_var("GOOSE_PROVIDER")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(p);
    }
    let cfg = read_yaml_file(&goose_config_path());
    config_active_provider(&cfg).map(str::to_string)
}

pub(crate) fn read_openrouter_key() -> Option<String> {
    read_secret_value("OPENROUTER_API_KEY")
}

pub(crate) fn read_copilot_token() -> Option<String> {
    read_secret_value("GITHUB_COPILOT_TOKEN")
        .or_else(|| read_secret_value("COPILOT_GITHUB_TOKEN"))
}

fn parse_chatgpt_token_json(v: &Value) -> Option<ActiveOAuthToken> {
    let access = non_empty_str(&v["access_token"])
        .or_else(|| non_empty_str(&v["accessToken"]))
        .or_else(|| non_empty_str(&v["tokens"]["access_token"]))
        .or_else(|| non_empty_str(&v["tokens"]["accessToken"]))?
        .to_string();
    let account_id = non_empty_str(&v["account_id"])
        .or_else(|| non_empty_str(&v["accountId"]))
        .or_else(|| non_empty_str(&v["chatgpt_account_id"]))
        .or_else(|| non_empty_str(&v["tokens"]["account_id"]))
        .map(str::to_string)
        .or_else(|| {
            non_empty_str(&v["id_token"])
                .or_else(|| non_empty_str(&v["idToken"]))
                .and_then(|jwt| decode_jwt_chatgpt_claims(jwt).0)
        })
        .or_else(|| decode_jwt_chatgpt_claims(&access).0);
    Some(ActiveOAuthToken { access, account_id })
}

pub(crate) fn read_chatgpt_oauth_in(
    config_dir: &Path,
    secrets_path: &Path,
) -> Option<ActiveOAuthToken> {
    // Goose 1.63 stores ChatGPT Codex OAuth tokens at `<config_dir>/chatgpt_codex/tokens.json`.
    let tokens_file = config_dir.join("chatgpt_codex").join("tokens.json");
    if let Ok(raw) = std::fs::read_to_string(&tokens_file) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(tok) = parse_chatgpt_token_json(&v) {
                return Some(tok);
            }
        }
    }
    // Fallback: `CHATGPT_CODEX_TOKEN` from `secrets.yaml` or host environment.
    let raw = read_yaml_file(secrets_path)
        .get("CHATGPT_CODEX_TOKEN")
        .cloned()
        .or_else(|| crate::tools::host_env_var("CHATGPT_CODEX_TOKEN"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    if raw.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(tok) = parse_chatgpt_token_json(&v) {
                return Some(tok);
            }
        }
    }
    let (account_id, _) = decode_jwt_chatgpt_claims(&raw);
    Some(ActiveOAuthToken {
        access: raw,
        account_id,
    })
}

pub(crate) fn read_chatgpt_oauth() -> Option<ActiveOAuthToken> {
    read_chatgpt_oauth_in(&goose_config_dir(), &goose_secrets_path())
}

fn file_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Return the newest mtime (ms) of any non-empty token cache file under `<config_dir>/databricks/oauth`.
fn databricks_oauth_cache_mtime(config_dir: &Path) -> Option<i64> {
    let oauth_path = config_dir.join("databricks").join("oauth");
    if oauth_path.is_file() {
        return std::fs::metadata(&oauth_path)
            .ok()
            .filter(|m| m.len() > 0)
            .map(|_| file_mtime_ms(&oauth_path));
    }
    let Ok(rd) = std::fs::read_dir(&oauth_path) else {
        return None;
    };
    let mut newest: Option<i64> = None;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Ok(meta) = std::fs::metadata(&p) {
                if meta.len() > 0 {
                    let mt = file_mtime_ms(&p);
                    newest = Some(newest.map_or(mt, |cur| cur.max(mt)));
                }
            }
        }
    }
    newest
}

fn read_all_credentials(
    config_dir: &Path,
    secrets_path: &Path,
    vault_path: &Path,
) -> Result<Vec<ProviderCredentialView>> {
    let vault = read_vault(vault_path)?;
    let secrets = read_yaml_file(secrets_path);
    let secrets_mtime = file_mtime_ms(secrets_path);

    let mut out = Vec::new();
    // Track Vault-managed API key providers separately from OAuth tokens so an existing Vault
    // API key for a dual-mode provider (`kimi_code`, `github_copilot`, `databricks`) never hides
    // a file-backed or `secrets.yaml` OAuth credential for the same provider.
    let mut vault_key_providers = std::collections::HashSet::new();
    let mut vault_secret_values = std::collections::HashSet::new();
    let mut file_oauth_providers = std::collections::HashSet::new();

    for e in &vault.entries {
        vault_key_providers.insert(e.provider_id.clone());
        vault_secret_values.insert((e.provider_id.clone(), e.api_key.trim().to_string()));
        let provider_name = provider_display_name(&e.provider_id);
        out.push(ProviderCredentialView {
            id: e.id.clone(),
            provider_id: e.provider_id.clone(),
            provider_name,
            label: e.label.clone(),
            auth_type: "key".into(),
            method_id: Some("key".into()),
            active: e.active,
            key_preview: Some(mask_key(&e.api_key)),
            updated_at: e.updated_at,
        });
    }

    // Surface Goose 1.63 file-backed OAuth tokens across all subscription providers.
    const OAUTH_TOKEN_FILES: &[(&str, &str, &str)] = &[
        ("chatgpt_codex", "chatgpt_codex", "tokens.json"),
        ("gemini_oauth", "gemini_oauth", "tokens.json"),
        ("xai_oauth", "xai_oauth", "tokens.json"),
        ("kimi_code", "kimicode", "token.json"),
    ];
    for &(pid, sub_dir, file_name) in OAUTH_TOKEN_FILES {
        let tokens_file = config_dir.join(sub_dir).join(file_name);
        if !tokens_file.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&tokens_file) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let has_token = parse_chatgpt_token_json(&v).is_some()
            || non_empty_str(&v["refresh_token"]).is_some()
            || non_empty_str(&v["token"]).is_some();
        if !has_token {
            continue;
        }
        let email = parse_chatgpt_token_json(&v)
            .and_then(|tok| decode_jwt_chatgpt_claims(&tok.access).1)
            .or_else(|| {
                non_empty_str(&v["id_token"])
                    .or_else(|| non_empty_str(&v["idToken"]))
                    .and_then(|jwt| decode_jwt_chatgpt_claims(jwt).1)
            })
            .or_else(|| non_empty_str(&v["email"]).map(str::to_string));
        let mtime = file_mtime_ms(&tokens_file);
        let display = provider_display_name(pid);
        file_oauth_providers.insert(pid.to_string());
        out.push(ProviderCredentialView {
            id: format!("oauth:{pid}"),
            provider_id: pid.into(),
            provider_name: display.clone(),
            label: email.unwrap_or_else(|| format!("{display} (OAuth)")),
            auth_type: "oauth".into(),
            method_id: None,
            active: true,
            key_preview: None,
            updated_at: mtime,
        });
    }

    // Surface pre-existing `secrets.yaml` entries: plain API keys are deduplicated against Vault
    // entries for the same provider, while OAuth tokens (e.g. `github_copilot` `gho_`/`ghu_`) are
    // surfaced unless the exact same token value is already tracked in the Vault.
    for entry in goose_catalog() {
        if file_oauth_providers.contains(&entry.id) {
            continue;
        }
        let found = entry
            .env_vars
            .iter()
            .find_map(|k| secrets.get(k).map(|v| (k.as_str(), v.as_str())))
            .filter(|(_, v)| !v.trim().is_empty());
        if let Some((_, val)) = found {
            let trimmed_val = val.trim();
            let is_oauth_secret = matches!(
                entry.id.as_str(),
                "chatgpt_codex" | "gemini_oauth" | "xai_oauth"
            ) || (entry.id == "github_copilot"
                && (trimmed_val.starts_with("gho_") || trimmed_val.starts_with("ghu_")));
            if is_oauth_secret {
                if vault_secret_values.contains(&(entry.id.clone(), trimmed_val.to_string())) {
                    continue;
                }
            } else if vault_key_providers.contains(&entry.id) {
                continue;
            }
            let auth_type = if is_oauth_secret { "oauth" } else { "key" };
            out.push(ProviderCredentialView {
                id: format!("secrets:{}", entry.id),
                provider_id: entry.id.clone(),
                provider_name: entry.name.clone(),
                label: if is_oauth_secret {
                    format!("{} (OAuth)", entry.name)
                } else {
                    format!("{} (secrets.yaml)", entry.name)
                },
                auth_type: auth_type.into(),
                method_id: None,
                active: true,
                key_preview: (auth_type == "key").then(|| mask_key(trimmed_val)),
                updated_at: secrets_mtime,
            });
        }
    }

    // Surface Databricks OAuth only when a real OAuth cache exists on disk OR Goose finished
    // configuring `active_provider: databricks` (Goose 1.63) / `GOOSE_PROVIDER: databricks`
    // with `DATABRICKS_HOST` and no PAT token. Bare `DATABRICKS_HOST` alone is written before
    // OAuth completes and must not report connected if the user cancelled browser authorization.
    {
        let cfg_path = config_dir.join("config.yaml");
        let cfg = read_yaml_file(&cfg_path);
        let host = cfg
            .get("DATABRICKS_HOST")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let is_active_databricks = config_active_provider(&cfg) == Some("databricks");
        let has_databricks_pat = secrets
            .get("DATABRICKS_TOKEN")
            .map(|s| s.trim())
            .is_some_and(|s| !s.is_empty());
        let oauth_cache_mtime = databricks_oauth_cache_mtime(config_dir);
        if oauth_cache_mtime.is_some()
            || (host.is_some() && is_active_databricks && !has_databricks_pat)
        {
            let mtime = oauth_cache_mtime.unwrap_or_else(|| file_mtime_ms(&cfg_path));
            let display = provider_display_name("databricks");
            out.push(ProviderCredentialView {
                id: "oauth:databricks".into(),
                provider_id: "databricks".into(),
                provider_name: display.clone(),
                label: host
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{display} (OAuth)")),
                auth_type: "oauth".into(),
                method_id: None,
                active: true,
                key_preview: None,
                updated_at: mtime,
            });
        }
    }

    out.sort_by(|a, b| a.provider_id.cmp(&b.provider_id).then(a.id.cmp(&b.id)));
    Ok(out)
}

pub(crate) fn summary_counts_from(
    config_dir: &Path,
    secrets_path: &Path,
    vault_path: &Path,
) -> (usize, Option<String>) {
    let Ok(creds) = read_all_credentials(config_dir, secrets_path, vault_path) else {
        return (0, None);
    };
    if creds.is_empty() {
        return (0, None);
    }
    let mut names = Vec::new();
    for c in &creds {
        if !names.contains(&c.provider_name) {
            names.push(c.provider_name.clone());
        }
    }
    (creds.len(), format_provider_names_label(&names))
}

pub(crate) fn summary_counts() -> (usize, Option<String>) {
    let _guard = GOOSE_AUTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    summary_counts_from(&goose_config_dir(), &goose_secrets_path(), &goose_vault_path())
}

pub(crate) fn list(logins: Vec<AccountLoginUpdate>) -> Result<ProviderAuthSummary> {
    let _guard = GOOSE_AUTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let catalog = goose_catalog();
    let detected_env_vars = detected_env_vars_from_catalog(&catalog);
    let credentials =
        read_all_credentials(&goose_config_dir(), &goose_secrets_path(), &goose_vault_path())?;
    let agent = AgentId::builtin(super::ID);
    Ok(ProviderAuthSummary {
        tool: agent.legacy_tool_fallback(),
        agent: Some(agent),
        credentials,
        catalog,
        detected_env_vars,
        logins,
        ui_hints: Some(ProviderAuthUiHints {
            empty_desc_key: Some("providerEmptyDescGoose".into()),
            import_placeholder_key: Some("providerImportPlaceholderGoose".into()),
            cli_login_command: Some("goose configure".into()),
        }),
    })
}

fn ensure_default_provider_in_config(config_path: &Path, provider_id: &str) {
    let cfg = read_yaml_file(config_path);
    if config_active_provider(&cfg).is_some() {
        return;
    }
    let mut updates: Vec<(&str, Option<&str>)> = vec![("GOOSE_PROVIDER", Some(provider_id))];
    if !cfg.get("GOOSE_MODEL").is_some_and(|s| !s.trim().is_empty()) {
        if let Some(m) = default_model_for_provider(provider_id) {
            updates.push(("GOOSE_MODEL", Some(m)));
        }
    }
    let _ = update_flat_yaml_file(config_path, &updates, false, false);
}

fn write_active_secret_for_provider(secrets_path: &Path, pid: &str, key: Option<&str>) -> Result<()> {
    let keys = all_secret_keys(pid);
    let primary = keys.first().cloned().unwrap_or_else(|| primary_secret_key(pid));
    let mut updates: Vec<(&str, Option<&str>)> = Vec::with_capacity(keys.len());
    for k in &keys {
        if *k == primary {
            updates.push((k.as_str(), key));
        } else {
            // Clear alias keys so stale aliases never shadow the active key or survive deletion.
            updates.push((k.as_str(), None));
        }
    }
    update_flat_yaml_file(secrets_path, &updates, true, true)
}

/// Preserve any pre-existing key in `secrets.yaml` inside the vault before adding the first
/// managed entry for `pid`, preventing silent overwrite when saving an inactive key.
fn seed_existing_secret_into_vault(
    vault: &mut GooseVault,
    secrets_path: &Path,
    pid: &str,
    incoming_key: &str,
    now: i64,
) {
    if vault.entries.iter().any(|e| e.provider_id == pid) {
        return;
    }
    let secrets = read_yaml_file(secrets_path);
    let existing = all_secret_keys(pid)
        .into_iter()
        .find_map(|k| secrets.get(&k).cloned())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != incoming_key);
    if let Some(prev_key) = existing {
        vault.entries.push(GooseVaultEntry {
            id: format!("gs-{}", uuid::Uuid::new_v4().simple()),
            provider_id: pid.to_string(),
            label: format!("{} (secrets.yaml)", provider_display_name(pid)),
            api_key: prev_key,
            active: true,
            updated_at: now,
        });
    }
}

fn save_key_at(
    config_path: &Path,
    secrets_path: &Path,
    vault_path: &Path,
    provider_id: &str,
    api_key: &str,
    label: Option<&str>,
    active: bool,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    let key = validate_secret_value(api_key)?;
    let mut vault = read_vault(vault_path)?;
    let now = crate::util::now_ms();

    seed_existing_secret_into_vault(&mut vault, secrets_path, &pid, &key, now);

    let has_active_for_pid = vault
        .entries
        .iter()
        .any(|e| e.provider_id == pid && e.active);
    let make_active = active || !has_active_for_pid;

    if make_active {
        for e in &mut vault.entries {
            if e.provider_id == pid {
                e.active = false;
            }
        }
    }

    let lbl = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} API Key", provider_display_name(&pid)));

    vault.entries.push(GooseVaultEntry {
        id: format!("gs-{}", uuid::Uuid::new_v4().simple()),
        provider_id: pid.clone(),
        label: lbl,
        api_key: key.clone(),
        active: make_active,
        updated_at: now,
    });
    write_vault(vault_path, &vault)?;

    if make_active {
        write_active_secret_for_provider(secrets_path, &pid, Some(&key))?;
        ensure_default_provider_in_config(config_path, &pid);
    }
    Ok(())
}

pub(crate) fn save_key(
    _settings: &DaemonSettings,
    provider_id: &str,
    api_key: &str,
    label: Option<&str>,
    active: bool,
) -> Result<()> {
    let _guard = GOOSE_AUTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    save_key_at(
        &goose_config_path(),
        &goose_secrets_path(),
        &goose_vault_path(),
        provider_id,
        api_key,
        label,
        active,
    )
}

fn switch_credential_at(
    config_path: &Path,
    secrets_path: &Path,
    vault_path: &Path,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    let mut vault = read_vault(vault_path)?;
    let target_key = vault
        .entries
        .iter()
        .find(|e| e.provider_id == pid && e.id == credential_id)
        .map(|e| e.api_key.clone());
    let Some(key) = target_key else {
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.notFound",
            format!("Credential {credential_id} not found"),
        )
        .param("id", credential_id));
    };
    for e in &mut vault.entries {
        if e.provider_id == pid {
            e.active = e.id == credential_id;
        }
    }
    write_vault(vault_path, &vault)?;
    write_active_secret_for_provider(secrets_path, &pid, Some(&key))?;
    ensure_default_provider_in_config(config_path, &pid);
    Ok(())
}

pub(crate) fn switch_credential(
    _settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let _guard = GOOSE_AUTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    switch_credential_at(
        &goose_config_path(),
        &goose_secrets_path(),
        &goose_vault_path(),
        provider_id,
        credential_id,
    )
}

fn remove_credential_at(
    config_dir: &Path,
    secrets_path: &Path,
    vault_path: &Path,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    if credential_id.starts_with("secrets:") {
        if credential_id != format!("secrets:{pid}") {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "account.notFound",
                format!("Credential {credential_id} not found"),
            )
            .param("id", credential_id));
        }
        write_active_secret_for_provider(secrets_path, &pid, None)?;
        return Ok(());
    }
    if credential_id.starts_with("oauth:") {
        let valid_oauth = credential_id == format!("oauth:{pid}")
            && matches!(
                pid.as_str(),
                "chatgpt_codex" | "gemini_oauth" | "xai_oauth" | "kimi_code" | "databricks"
            );
        if !valid_oauth {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "account.notFound",
                format!("Credential {credential_id} not found"),
            )
            .param("id", credential_id));
        }
        let rel_file = match pid.as_str() {
            "chatgpt_codex" => Some(("chatgpt_codex", "tokens.json")),
            "gemini_oauth" => Some(("gemini_oauth", "tokens.json")),
            "xai_oauth" => Some(("xai_oauth", "tokens.json")),
            "kimi_code" => Some(("kimicode", "token.json")),
            _ => None,
        };
        if let Some((sub, fname)) = rel_file {
            let tokens_file = config_dir.join(sub).join(fname);
            if tokens_file.is_file() {
                let _ = std::fs::remove_file(&tokens_file);
            }
        }
        if pid == "databricks" {
            let oauth_cache = config_dir.join("databricks").join("oauth");
            if oauth_cache.is_dir() {
                let _ = std::fs::remove_dir_all(&oauth_cache);
            } else if oauth_cache.is_file() {
                let _ = std::fs::remove_file(&oauth_cache);
            }
            let cfg_path = config_dir.join("config.yaml");
            if cfg_path.is_file() {
                let cfg = read_yaml_file(&cfg_path);
                let mut updates: Vec<(&str, Option<&str>)> = vec![("DATABRICKS_HOST", None)];
                if cfg.get("active_provider").map(|s| s.trim()) == Some("databricks") {
                    updates.push(("active_provider", None));
                }
                if cfg.get("GOOSE_PROVIDER").map(|s| s.trim()) == Some("databricks") {
                    updates.push(("GOOSE_PROVIDER", None));
                }
                let _ = update_flat_yaml_file(&cfg_path, &updates, false, false);
            }
        }
        // Only clear `secrets.yaml` for `pid` when no active Vault API key shares this provider.
        let has_active_vault_key = read_vault(vault_path)
            .map(|v| v.entries.iter().any(|e| e.provider_id == pid && e.active))
            .unwrap_or(false);
        if !has_active_vault_key {
            write_active_secret_for_provider(secrets_path, &pid, None)?;
        }
        return Ok(());
    }
    let mut vault = read_vault(vault_path)?;
    let before = vault.entries.len();
    let removed_active = vault
        .entries
        .iter()
        .any(|e| e.provider_id == pid && e.id == credential_id && e.active);
    vault
        .entries
        .retain(|e| !(e.provider_id == pid && e.id == credential_id));
    if vault.entries.len() == before {
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.notFound",
            format!("Credential {credential_id} not found"),
        )
        .param("id", credential_id));
    }
    if removed_active {
        if let Some(next) = vault.entries.iter_mut().find(|e| e.provider_id == pid) {
            next.active = true;
            let next_key = next.api_key.clone();
            write_vault(vault_path, &vault)?;
            write_active_secret_for_provider(secrets_path, &pid, Some(&next_key))?;
            return Ok(());
        } else {
            write_active_secret_for_provider(secrets_path, &pid, None)?;
        }
    }
    write_vault(vault_path, &vault)?;
    Ok(())
}

pub(crate) fn remove_credential(
    _settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let _guard = GOOSE_AUTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    remove_credential_at(
        &goose_config_dir(),
        &goose_secrets_path(),
        &goose_vault_path(),
        provider_id,
        credential_id,
    )
}

pub(crate) fn export_credentials(
    _settings: &DaemonSettings,
    provider_id: Option<&str>,
) -> Result<String> {
    let _guard = GOOSE_AUTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let vault = read_vault(&goose_vault_path())?;
    let secrets = read_yaml_file(&goose_secrets_path());
    let filter = provider_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|p| validate_cli_token(p, "providerId"))
        .transpose()?;

    let mut out = Map::new();
    for e in &vault.entries {
        if e.active && filter.as_deref().is_none_or(|f| f == e.provider_id) {
            out.insert(
                e.provider_id.clone(),
                json!({"type": "api_key", "key": e.api_key, "label": e.label}),
            );
        }
    }
    for cat in goose_catalog() {
        if !cat.methods.iter().any(|m| m.kind == "apiKey") {
            continue;
        }
        if out.contains_key(&cat.id) || filter.as_deref().is_some_and(|f| f != cat.id) {
            continue;
        }
        if let Some(v) = cat
            .env_vars
            .iter()
            .find_map(|k| secrets.get(k))
            .filter(|v| !v.trim().is_empty())
        {
            out.insert(cat.id, json!({"type": "api_key", "key": v}));
        }
    }
    Ok(serde_json::to_string_pretty(&Value::Object(out))?)
}

fn import_credentials_at(
    config_path: &Path,
    secrets_path: &Path,
    vault_path: &Path,
    bundle: &str,
) -> Result<usize> {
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
            "account.gooseInvalidAuthBundle",
            "Invalid Goose credential bundle (expected a JSON object mapping provider IDs to API keys)",
        )
    })?;
    let Some(obj) = val.as_object() else {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.gooseInvalidAuthBundle",
            "Invalid Goose credential bundle (expected a JSON object)",
        ));
    };
    if obj.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerImportEmpty",
            "Credential bundle contains no entries",
        ));
    }

    // Validate the ENTIRE bundle before touching disk so malformed entries never leave partial writes.
    let mut parsed: Vec<(String, String, Option<String>)> = Vec::new();
    for (k, v) in obj {
        let pid = validate_cli_token(k, "providerId")?;
        let raw_key = v
            .as_str()
            .or_else(|| v["key"].as_str())
            .or_else(|| v["apiKey"].as_str());
        let Some(raw_key) = raw_key.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let key = validate_secret_value(raw_key)?;
        let label = v["label"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        parsed.push((pid, key, label));
    }
    if parsed.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.providerImportEmpty",
            "Credential bundle contains no valid API keys",
        ));
    }

    let _guard = GOOSE_AUTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut vault = read_vault(vault_path)?;
    let now = crate::util::now_ms();
    let mut active_updates: Vec<(String, String)> = Vec::new();

    for (pid, key, label) in &parsed {
        seed_existing_secret_into_vault(&mut vault, secrets_path, pid, key, now);
        for e in &mut vault.entries {
            if e.provider_id == *pid {
                e.active = false;
            }
        }
        // Deduplicate by (provider_id, api_key): update existing entry instead of duplicating.
        if let Some(existing) = vault
            .entries
            .iter_mut()
            .find(|e| e.provider_id == *pid && e.api_key == *key)
        {
            if let Some(l) = label {
                existing.label = l.clone();
            }
            existing.active = true;
            existing.updated_at = now;
        } else {
            let lbl = label
                .clone()
                .unwrap_or_else(|| format!("{} API Key", provider_display_name(pid)));
            vault.entries.push(GooseVaultEntry {
                id: format!("gs-{}", uuid::Uuid::new_v4().simple()),
                provider_id: pid.clone(),
                label: lbl,
                api_key: key.clone(),
                active: true,
                updated_at: now,
            });
        }
        active_updates.push((pid.clone(), key.clone()));
    }

    write_vault(vault_path, &vault)?;
    for (pid, key) in &active_updates {
        write_active_secret_for_provider(secrets_path, pid, Some(key))?;
        ensure_default_provider_in_config(config_path, pid);
    }
    Ok(parsed.len())
}

pub(crate) fn import_credentials(_settings: &DaemonSettings, bundle: &str) -> Result<usize> {
    import_credentials_at(
        &goose_config_path(),
        &goose_secrets_path(),
        &goose_vault_path(),
        bundle,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GooseMenuStage {
    Start,
    PickProvider {
        row_idx: usize,
        selected_idx: Option<usize>,
    },
    WaitSearchInput,
    WaitSearchResultsMenu,
    PickSearchResult {
        row_idx: usize,
        selected_idx: Option<usize>,
    },
    Auth,
    SelectModel,
    PostModel,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GooseActivePrompt {
    UsageData,
    SetupMethod,
    ConfigureMenu,
    UpdateValue,
    DatabricksHost,
    SetDatabricksToken,
    SaveKeyring,
    AdvancedSettings,
    FilteringModels,
}

/// Stateful responder driving Goose 1.63's interactive `cliclack` `goose configure` wizard:
/// - sends raw single-key `y`/`n` confirms without trailing `\r` (preventing `\r` from leaking
///   into the next screen and hijacking fresh installs into OpenRouter Login),
/// - computes exact down-arrow steps from the highlighted provider row to `Search all providers...`
///   and immediately confirms when the target provider is already active on screen 1,
/// - deduplicates `cliclack` per-keystroke prompt redraws via `active_prompt` / stage transitions,
/// - handles Databricks re-login (`Enter new value for DATABRICKS_HOST` + existing `DATABRICKS_TOKEN`),
/// - handles both paginated (>20 models: `Filtering models` + `Start a new search...`) and direct
///   (<=20 / single model) post-login model pickers plus optional thinking-effort selection.
struct GooseConfigureResponder {
    provider_id: String,
    search_query: String,
    select_needle: String,
    databricks_host: Option<String>,
    stage: GooseMenuStage,
    active_prompt: Option<GooseActivePrompt>,
    databricks_token_ctx: bool,
}

impl GooseConfigureResponder {
    fn new(
        provider_id: &str,
        search_query: &str,
        select_needle: &str,
        databricks_host: Option<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.to_string(),
            search_query: search_query.to_string(),
            select_needle: select_needle.to_string(),
            databricks_host,
            stage: GooseMenuStage::Start,
            active_prompt: None,
            databricks_token_ctx: false,
        }
    }

    fn parse_menu_option(clean: &str) -> Option<(bool, String)> {
        let opt = clean.trim_start_matches(['│', ' ']);
        if let Some(rest) = opt.strip_prefix('●') {
            Some((true, rest.trim().to_ascii_lowercase()))
        } else if let Some(rest) = opt.strip_prefix('○') {
            Some((false, rest.trim().to_ascii_lowercase()))
        } else {
            None
        }
    }

    fn matches_provider_label(item_low: &str, needle: &str) -> bool {
        let Some(rest) = item_low.strip_prefix(needle) else {
            return false;
        };
        // Require exact end-of-name or description parenthetical so "github copilot" never matches
        // "github copilot cli (acp)" and "databricks" never matches "databricks ai gateway".
        rest.is_empty() || rest.starts_with(" (")
    }

    /// Extract the trailing `◆` or `◇` prompt header even if a spinner/redraw prefix remained on
    /// the same line (defense-in-depth alongside PTY `\r`/`\x1b[2K` overwrite collapsing).
    fn prompt_header_slice(clean: &str) -> Option<&str> {
        if clean.starts_with(['◆', '◇']) {
            return Some(clean);
        }
        clean.rfind(['◆', '◇']).map(|idx| &clean[idx..])
    }

    fn on_line(&mut self, clean: &str, low: &str) -> Option<LoginPtyReply> {
        match self.stage {
            GooseMenuStage::Start => {
                let header = Self::prompt_header_slice(clean)?;
                if header.starts_with('◇') {
                    self.active_prompt = None;
                    return None;
                }
                let hlow = header.to_ascii_lowercase();
                if hlow.contains("anonymous usage data") {
                    if self.active_prompt != Some(GooseActivePrompt::UsageData) {
                        self.active_prompt = Some(GooseActivePrompt::UsageData);
                        return Some(LoginPtyReply::Raw("n".into()));
                    }
                    return None;
                }
                if hlow.contains("how would you like to set up your provider") {
                    if self.active_prompt != Some(GooseActivePrompt::SetupMethod) {
                        self.active_prompt = Some(GooseActivePrompt::SetupMethod);
                        return Some(LoginPtyReply::Raw("\x1b[B\x1b[B\r".into()));
                    }
                    return None;
                }
                if hlow.contains("what would you like to configure") {
                    if self.active_prompt != Some(GooseActivePrompt::ConfigureMenu) {
                        self.active_prompt = Some(GooseActivePrompt::ConfigureMenu);
                        return Some(LoginPtyReply::Raw("\r".into()));
                    }
                    return None;
                }
                if hlow.contains("which model provider should we use") {
                    self.active_prompt = None;
                    self.stage = GooseMenuStage::PickProvider {
                        row_idx: 0,
                        selected_idx: None,
                    };
                }
                None
            }
            GooseMenuStage::PickProvider {
                mut row_idx,
                mut selected_idx,
            } => {
                let (is_selected, item_low) = Self::parse_menu_option(clean)?;
                if is_selected {
                    if Self::matches_provider_label(&item_low, &self.select_needle) {
                        self.stage = GooseMenuStage::Auth;
                        self.active_prompt = None;
                        return Some(LoginPtyReply::Raw("\r".into()));
                    }
                    if item_low.contains("search all providers") {
                        self.stage = GooseMenuStage::WaitSearchInput;
                        return Some(LoginPtyReply::Raw("\r".into()));
                    }
                    selected_idx = Some(row_idx);
                    row_idx += 1;
                } else {
                    if item_low.contains("search all providers") {
                        let downs = row_idx.saturating_sub(selected_idx.unwrap_or(0));
                        self.stage = GooseMenuStage::WaitSearchInput;
                        return Some(LoginPtyReply::Raw(format!("{}\r", "\x1b[B".repeat(downs))));
                    }
                    row_idx += 1;
                }
                self.stage = GooseMenuStage::PickProvider {
                    row_idx,
                    selected_idx,
                };
                None
            }
            GooseMenuStage::WaitSearchInput => {
                let header = Self::prompt_header_slice(clean)?;
                if header.starts_with('◆')
                    && header.to_ascii_lowercase().contains("search model providers")
                {
                    self.stage = GooseMenuStage::WaitSearchResultsMenu;
                    return Some(LoginPtyReply::Line(self.search_query.clone()));
                }
                None
            }
            GooseMenuStage::WaitSearchResultsMenu => {
                let header = Self::prompt_header_slice(clean)?;
                if header.starts_with('◆')
                    && header
                        .to_ascii_lowercase()
                        .contains("which model provider should we use")
                {
                    self.stage = GooseMenuStage::PickSearchResult {
                        row_idx: 0,
                        selected_idx: None,
                    };
                }
                None
            }
            GooseMenuStage::PickSearchResult {
                mut row_idx,
                mut selected_idx,
            } => {
                let (is_selected, item_low) = Self::parse_menu_option(clean)?;
                if is_selected {
                    if Self::matches_provider_label(&item_low, &self.select_needle) {
                        self.stage = GooseMenuStage::Auth;
                        self.active_prompt = None;
                        return Some(LoginPtyReply::Raw("\r".into()));
                    }
                    selected_idx = Some(row_idx);
                    row_idx += 1;
                } else {
                    if Self::matches_provider_label(&item_low, &self.select_needle) {
                        let downs = row_idx.saturating_sub(selected_idx.unwrap_or(0));
                        self.stage = GooseMenuStage::Auth;
                        self.active_prompt = None;
                        return Some(LoginPtyReply::Raw(format!("{}\r", "\x1b[B".repeat(downs))));
                    }
                    row_idx += 1;
                }
                self.stage = GooseMenuStage::PickSearchResult {
                    row_idx,
                    selected_idx,
                };
                None
            }
            GooseMenuStage::Auth => {
                if low.contains("databricks_token") {
                    self.databricks_token_ctx = true;
                } else if low.contains("databricks_host") {
                    self.databricks_token_ctx = false;
                }
                let header = Self::prompt_header_slice(clean)?;
                if header.starts_with('◇') {
                    self.active_prompt = None;
                    return None;
                }
                let hlow = header.to_ascii_lowercase();
                if hlow.contains("would you like to update this value") {
                    if self.active_prompt != Some(GooseActivePrompt::UpdateValue) {
                        self.active_prompt = Some(GooseActivePrompt::UpdateValue);
                        if self.provider_id == "databricks" && self.databricks_token_ctx {
                            // If a keyring-stored DATABRICKS_TOKEN survived preflight checks,
                            // answering `n` would make Goose skip OAuth and reuse the PAT while
                            // exiting 0. Abort with Ctrl-C so the user sees a real error instead
                            // of a false OAuth success.
                            self.stage = GooseMenuStage::Done;
                            return Some(LoginPtyReply::Raw("\x03".into()));
                        }
                        return Some(LoginPtyReply::Raw("y".into()));
                    }
                    return None;
                }
                if hlow.contains("requires databricks_host")
                    || hlow.contains("new value for databricks_host")
                    || hlow.contains("enter value for databricks_host")
                {
                    if self.active_prompt != Some(GooseActivePrompt::DatabricksHost) {
                        if let Some(host) = self.databricks_host.clone() {
                            self.active_prompt = Some(GooseActivePrompt::DatabricksHost);
                            return Some(LoginPtyReply::Line(host));
                        }
                    }
                    return None;
                }
                if hlow.contains("set databricks_token") {
                    if self.active_prompt != Some(GooseActivePrompt::SetDatabricksToken) {
                        self.active_prompt = Some(GooseActivePrompt::SetDatabricksToken);
                        return Some(LoginPtyReply::Raw("n".into()));
                    }
                    return None;
                }
                if hlow.contains("save this value to your keyring") {
                    if self.active_prompt != Some(GooseActivePrompt::SaveKeyring) {
                        self.active_prompt = Some(GooseActivePrompt::SaveKeyring);
                        return Some(LoginPtyReply::Raw("y".into()));
                    }
                    return None;
                }
                if hlow.contains("would you like to configure advanced settings") {
                    if self.active_prompt != Some(GooseActivePrompt::AdvancedSettings) {
                        self.active_prompt = Some(GooseActivePrompt::AdvancedSettings);
                        return Some(LoginPtyReply::Raw("n".into()));
                    }
                    return None;
                }
                if hlow.contains("filtering models") {
                    if self.active_prompt != Some(GooseActivePrompt::FilteringModels) {
                        self.active_prompt = Some(GooseActivePrompt::FilteringModels);
                        return Some(LoginPtyReply::Raw("\r".into()));
                    }
                    return None;
                }
                if hlow.contains("select a model")
                    || hlow.contains("select model")
                    || hlow.contains("enter a model from that provider")
                {
                    self.active_prompt = None;
                    self.stage = GooseMenuStage::SelectModel;
                }
                None
            }
            GooseMenuStage::SelectModel => {
                if let Some((true, item_low)) = Self::parse_menu_option(clean) {
                    self.stage = GooseMenuStage::PostModel;
                    if item_low.contains("start a new search")
                        || item_low.contains("search all models")
                    {
                        return Some(LoginPtyReply::Raw("\x1b[B\r".into()));
                    }
                    return Some(LoginPtyReply::Raw("\r".into()));
                }
                None
            }
            GooseMenuStage::PostModel => {
                let header = Self::prompt_header_slice(clean)?;
                if header.starts_with('◆')
                    && header
                        .to_ascii_lowercase()
                        .contains("select thinking effort")
                {
                    self.stage = GooseMenuStage::Done;
                    return Some(LoginPtyReply::Raw("\r".into()));
                }
                None
            }
            GooseMenuStage::Done => None,
        }
    }
}

fn prepare_login_with_sources(
    provider_id: &str,
    method: &str,
    answers: &BTreeMap<String, String>,
    secrets_path: &Path,
    host_databricks_token: Option<&str>,
) -> Result<ProviderLoginLaunch> {
    let (search_query, select_needle, databricks_host): (&str, &str, Option<String>) =
        match (provider_id, method) {
            ("chatgpt_codex", "oauth") => ("ChatGPT Codex", "chatgpt codex", None),
            ("github_copilot", "device") => ("GitHub Copilot", "github copilot", None),
            ("kimi_code", "device") => ("Kimi Code", "kimi code", None),
            ("xai_oauth", "oauth") => ("SuperGrok", "xai (supergrok subscription)", None),
            ("gemini_oauth", "oauth") => ("Gemini (OAuth)", "gemini", None),
            ("databricks", "oauth") => {
                let host = answers
                    .get("host")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "account.invalidProviderParam",
                            "Databricks workspace host URL is required",
                        )
                        .param("field", "host")
                    })?;
                if !host.starts_with("https://") && !host.starts_with("http://") {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.invalidProviderParam",
                        "Databricks workspace host must start with https://",
                    )
                    .param("field", "host"));
                }
                let has_file_pat = read_yaml_file(secrets_path)
                    .get("DATABRICKS_TOKEN")
                    .map(|s| s.trim())
                    .is_some_and(|s| !s.is_empty());
                let has_env_pat = host_databricks_token
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if has_file_pat || has_env_pat {
                    bail!(AppError::coded(
                        error_codes::CONFLICT,
                        "account.databricksTokenConflict",
                        "Remove or unset DATABRICKS_TOKEN before starting Databricks OAuth sign-in, otherwise Goose will reuse the existing PAT instead of launching OAuth.",
                    ));
                }
                ("Databricks", "databricks", Some(host.to_string()))
            }
            _ => bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "account.loginUnsupported",
                "Run `goose configure` in a terminal to complete interactive login for this Goose provider.",
            )),
        };

    let mut responder =
        GooseConfigureResponder::new(provider_id, search_query, select_needle, databricks_host);
    let mut env_set = Vec::new();
    if should_disable_keyring(&BTreeMap::new()) {
        env_set.push(("GOOSE_DISABLE_KEYRING".into(), "true".into()));
    }

    Ok(ProviderLoginLaunch {
        args: vec!["configure".into()],
        env_set,
        auto_answers: Vec::new(),
        pty_responder: Some(Box::new(move |clean, low| responder.on_line(clean, low))),
        capture_browser_url: true,
    })
}

pub(crate) fn prepare_login(
    provider_id: &str,
    method: &str,
    answers: &BTreeMap<String, String>,
) -> Result<ProviderLoginLaunch> {
    let host_pat = crate::tools::host_env_var("DATABRICKS_TOKEN");
    prepare_login_with_sources(
        provider_id,
        method,
        answers,
        &goose_secrets_path(),
        host_pat.as_deref(),
    )
}

pub(crate) fn inspect_login_line(clean: &str, low: &str, _has_code: bool) -> LoginOutputAction {
    let input_error = if low.contains("databricks_token is already configured") {
        Some(
            "Remove or unset DATABRICKS_TOKEN before starting Databricks OAuth sign-in, otherwise Goose will reuse the existing PAT instead of launching OAuth."
                .to_string(),
        )
    } else if clean.starts_with('■') {
        let msg = clean.trim_start_matches('■').trim();
        let msg_low = msg.to_ascii_lowercase();
        if msg.is_empty() || msg_low.starts_with("would you like to update this value") {
            None
        } else {
            Some(msg.to_string())
        }
    } else {
        None
    };
    LoginOutputAction {
        input_error,
        // Never treat `goose configure` TUI menu prompts as manual stdin inputs; browser PKCE flows
        // expose the remote-callback paste box through `ingest_captured_browser_url` instead.
        needs_manual_input: Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_update_preserves_comments_and_nested_sections() {
        let dir = std::env::temp_dir().join(format!("yi-goose-yaml-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.yaml");
        std::fs::write(
            &cfg,
            "# Goose config\nGOOSE_PROVIDER: openai # inline comment\nMULTILINE: |\n  line1\n  line2\nextensions:\n  developer:\n    enabled: true\n",
        )
        .unwrap();
        update_flat_yaml_file(
            &cfg,
            &[
                ("GOOSE_PROVIDER", Some("anthropic")),
                ("GOOSE_MODEL", Some("claude-sonnet-4")),
                ("MULTILINE", None),
            ],
            false,
            false,
        )
        .unwrap();
        let raw = std::fs::read_to_string(&cfg).unwrap();
        assert!(raw.contains("# Goose config"));
        assert!(raw.contains("GOOSE_PROVIDER: anthropic"));
        assert!(raw.contains("GOOSE_MODEL: claude-sonnet-4"));
        assert!(!raw.contains("line1"));
        assert!(raw.contains("  developer:\n    enabled: true"));
        let parsed = parse_flat_yaml(&raw);
        assert_eq!(parsed.get("GOOSE_PROVIDER").map(String::as_str), Some("anthropic"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn yaml_scalar_escapes_cr_control_and_reserved_values_roundtrip() {
        let tricky = [
            "true",
            "null",
            "12345",
            "*anchor",
            "-dash",
            "val\"with\\quote\tand\r\nlines",
        ];
        for v in tricky {
            let encoded = yaml_scalar(v, true);
            assert!(encoded.starts_with('"') && encoded.ends_with('"'));
            assert!(!encoded.contains('\r') && !encoded.contains('\n'));
            let line = format!("TEST_KEY: {encoded}\n");
            let parsed = parse_flat_yaml(&line);
            assert_eq!(parsed.get("TEST_KEY").map(String::as_str), Some(v));
        }
        // Quoted keys and inline comments parse cleanly too.
        let parsed = parse_flat_yaml("\"OPENAI_API_KEY\": 'sk-it''s-ok' # comment\nPLAIN: abc # trailing\n");
        assert_eq!(parsed.get("OPENAI_API_KEY").map(String::as_str), Some("sk-it's-ok"));
        assert_eq!(parsed.get("PLAIN").map(String::as_str), Some("abc"));
    }

    #[test]
    fn preserves_existing_secret_on_inactive_add_clears_aliases_and_removes_empty_secrets() {
        let dir = std::env::temp_dir().join(format!("yi-goose-vault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.yaml");
        let sec = dir.join("secrets.yaml");
        let vault = dir.join("credentials.json");

        // Pre-existing alias key in secrets.yaml (`GEMINI_API_KEY` for `google`).
        std::fs::write(&sec, "GEMINI_API_KEY: \"sk-preexisting\"\n").unwrap();

        // Saving a second key with active=false must preserve `sk-preexisting` as active!
        save_key_at(&cfg, &sec, &vault, "google", "sk-secondary", Some("Backup"), false).unwrap();
        let creds = read_all_credentials(&dir, &sec, &vault).unwrap();
        assert_eq!(creds.len(), 2);
        assert_eq!(
            read_yaml_file(&sec).get("GEMINI_API_KEY").map(String::as_str),
            Some("sk-preexisting")
        );

        // Switching to Backup writes GOOGLE_API_KEY and clears GEMINI_API_KEY alias.
        let backup_id = creds.iter().find(|c| c.label == "Backup").unwrap().id.clone();
        switch_credential_at(&cfg, &sec, &vault, "google", &backup_id).unwrap();
        let sec_map = read_yaml_file(&sec);
        assert_eq!(sec_map.get("GOOGLE_API_KEY").map(String::as_str), Some("sk-secondary"));
        assert!(!sec_map.contains_key("GEMINI_API_KEY"));

        // Removing all keys deletes the empty secrets.yaml so GOOSE_DISABLE_KEYRING isn't forced.
        for c in creds {
            remove_credential_at(&dir, &sec, &vault, "google", &c.id).unwrap();
        }
        assert!(!has_file_secrets_at(&sec));
        assert!(!sec.exists());

        // Rejects mismatched secrets:<other> credential_id and clears aliases on valid secrets:google.
        std::fs::write(&sec, "GEMINI_API_KEY: \"sk-alias-only\"\n").unwrap();
        assert!(remove_credential_at(&dir, &sec, &vault, "google", "secrets:openai").is_err());
        remove_credential_at(&dir, &sec, &vault, "google", "secrets:google").unwrap();
        assert!(!has_file_secrets_at(&sec));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_import_validates_upfront_and_deduplicates() {
        let dir = std::env::temp_dir().join(format!("yi-goose-imp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.yaml");
        let sec = dir.join("secrets.yaml");
        let vault = dir.join("credentials.json");

        // Bundle containing one valid entry and one invalid entry with CR injection must fail atomically.
        let bad = r#"{"openai":"sk-good","anthropic":"sk-bad\rINJECTED: 1"}"#;
        assert!(import_credentials_at(&cfg, &sec, &vault, bad).is_err());
        assert!(!vault.exists());
        assert!(!sec.exists());

        // Valid import followed by re-import deduplicates instead of creating duplicate entries.
        let good = r#"{"openai":{"key":"sk-same","label":"First"}}"#;
        assert_eq!(import_credentials_at(&cfg, &sec, &vault, good).unwrap(), 1);
        let good2 = r#"{"openai":{"key":"sk-same","label":"Renamed"}}"#;
        assert_eq!(import_credentials_at(&cfg, &sec, &vault, good2).unwrap(), 1);
        let creds = read_all_credentials(&dir, &sec, &vault).unwrap();
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].label, "Renamed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_goose_163_chatgpt_codex_tokens_json() {
        let dir = std::env::temp_dir().join(format!("yi-goose-codex-{}", uuid::Uuid::new_v4()));
        let codex_dir = dir.join("chatgpt_codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("tokens.json"),
            r#"{"access_token":"tok-abc","account_id":"acct-123"}"#,
        )
        .unwrap();
        let sec = dir.join("secrets.yaml");
        let vault = dir.join("credentials.json");

        let tok = read_chatgpt_oauth_in(&dir, &sec).unwrap();
        assert_eq!(tok.access, "tok-abc");
        assert_eq!(tok.account_id.as_deref(), Some("acct-123"));

        let creds = read_all_credentials(&dir, &sec, &vault).unwrap();
        assert!(creds.iter().any(|c| c.id == "oauth:chatgpt_codex" && c.auth_type == "oauth"));

        remove_credential_at(&dir, &sec, &vault, "chatgpt_codex", "oauth:chatgpt_codex").unwrap();
        assert!(!codex_dir.join("tokens.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flat_yaml_updater_handles_col0_comments_blank_lines_and_duplicate_keys() {
        let dir = std::env::temp_dir().join(format!("yi-goose-yaml-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.yaml");
        std::fs::write(
            &p,
            "MULTI: |\n  line1\n# col0 comment inside block\n  line2\n\nSINGLE: \"old\"\n\nDUP: \"a\"\nDUP: \"b\"\nKEEP: \"ok\"\n",
        )
        .unwrap();
        update_flat_yaml_file(
            &p,
            &[
                ("MULTI", Some("flat")),
                ("SINGLE", Some("new")),
                ("DUP", Some("deduped")),
            ],
            true,
            false,
        )
        .unwrap();
        let txt = std::fs::read_to_string(&p).unwrap();
        assert!(!txt.contains("  line1"));
        assert!(!txt.contains("  line2"));
        assert!(txt.contains("MULTI: \"flat\"\n\nSINGLE: \"new\"\n\nDUP: \"deduped\"\nKEEP: \"ok\""));
        assert_eq!(txt.matches("DUP:").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn goose_catalog_and_prepare_login_support_all_subscription_oauth_providers() {
        let dir = std::env::temp_dir().join(format!("yi-goose-prep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty_sec = dir.join("secrets.yaml");
        let cat = goose_catalog();
        for (pid, expected_kind, method_id) in [
            ("chatgpt_codex", "oauth", "oauth"),
            ("github_copilot", "device", "device"),
            ("kimi_code", "device", "device"),
            ("xai_oauth", "oauth", "oauth"),
            ("gemini_oauth", "oauth", "oauth"),
            ("databricks", "oauth", "oauth"),
        ] {
            let e = cat
                .iter()
                .find(|c| c.id == pid)
                .unwrap_or_else(|| panic!("missing catalog entry {pid}"));
            assert!(
                e.methods
                    .iter()
                    .any(|m| m.id == method_id && m.kind == expected_kind),
                "expected {expected_kind}/{method_id} on {pid}"
            );
            let mut ans = BTreeMap::new();
            if pid == "databricks" {
                // Missing required host must fail cleanly.
                assert!(prepare_login_with_sources(pid, method_id, &ans, &empty_sec, None).is_err());
                ans.insert("host".into(), "https://adb-123.azuredatabricks.net".into());
                // Existing DATABRICKS_TOKEN in host env or secrets.yaml must block OAuth start
                // so Goose cannot silently skip OAuth and reuse the PAT.
                let env_err = prepare_login_with_sources(
                    pid,
                    method_id,
                    &ans,
                    &empty_sec,
                    Some("dapi-host-pat"),
                )
                .err()
                .expect("host DATABRICKS_TOKEN must fail fast");
                assert_eq!(
                    env_err
                        .downcast_ref::<AppError>()
                        .and_then(|e| e.detail.as_ref())
                        .map(|d| d.key.as_str()),
                    Some("account.databricksTokenConflict")
                );
                let pat_sec = dir.join("pat-secrets.yaml");
                std::fs::write(&pat_sec, "DATABRICKS_TOKEN: \"dapi-file-pat\"\n").unwrap();
                let file_err = prepare_login_with_sources(pid, method_id, &ans, &pat_sec, None)
                    .err()
                    .expect("secrets.yaml DATABRICKS_TOKEN must fail fast");
                assert_eq!(
                    file_err
                        .downcast_ref::<AppError>()
                        .and_then(|e| e.detail.as_ref())
                        .map(|d| d.key.as_str()),
                    Some("account.databricksTokenConflict")
                );
            }
            let launch =
                prepare_login_with_sources(pid, method_id, &ans, &empty_sec, None).unwrap();
            assert_eq!(launch.args, vec!["configure"]);
            assert!(launch.capture_browser_url);
            assert!(launch.pty_responder.is_some());
            assert!(launch.auto_answers.is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn feed_responder(
        resp: &mut (dyn FnMut(&str, &str) -> Option<LoginPtyReply> + Send),
        lines: &[&str],
    ) -> Vec<LoginPtyReply> {
        let mut out = Vec::new();
        for l in lines {
            let clean = l.trim();
            let low = clean.to_ascii_lowercase();
            if let Some(reply) = resp(clean, &low) {
                out.push(reply);
            }
        }
        out
    }

    #[test]
    fn goose_responder_drives_fresh_install_existing_provider_and_active_target() {
        let dir = std::env::temp_dir().join(format!("yi-goose-resp1-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty_sec = dir.join("secrets.yaml");

        // 1. Fresh install: sends raw "n" (NO trailing '\r') on telemetry so OpenRouter Login is
        //    not accidentally accepted, selects Manual Configuration, steps dynamically from row 7
        //    (Anthropic) down 2 rows to Search all providers, searches, and confirms.
        let mut launch = prepare_login_with_sources(
            "chatgpt_codex",
            "oauth",
            &BTreeMap::new(),
            &empty_sec,
            None,
        )
        .unwrap();
        let mut resp = launch.pty_responder.take().unwrap();
        let replies = feed_responder(
            resp.as_mut(),
            &[
                "◆  Would you like to help improve goose by sharing anonymous usage data?",
                "│  ● Yes / ○ No",
                "◇  Would you like to help improve goose by sharing anonymous usage data?",
                "◆  How would you like to set up your provider?",
                "│  ● OpenRouter Login (Recommended)",
                "◆  How would you like to set up your provider?", // redraw must be ignored
                "◇  How would you like to set up your provider?",
                "◆  Which model provider should we use?",
                "│  ○ AI/ML API",
                "│  ○ AIHubMix",
                "│  ○ AIgateway",
                "│  ○ Alibaba (Qwen)",
                "│  ○ Amazon Bedrock",
                "│  ○ Amazon SageMaker TGI",
                "│  ○ Amp",
                "│  ● Anthropic (Claude models)",
                "│  ○ Azure OpenAI",
                "│  ○ Search all providers...",
                "◆  Search model providers",
                "◆  Search model providers", // keystroke echo redraws
                "◇  Search model providers",
                "◆  Which model provider should we use?",
                "│  ● ChatGPT Codex (Use your ChatGPT Plus/Pro subscription)",
                "│  ○ Amp",
            ],
        );
        assert_eq!(
            replies,
            vec![
                LoginPtyReply::Raw("n".into()),
                LoginPtyReply::Raw("\x1b[B\x1b[B\r".into()),
                LoginPtyReply::Raw("\x1b[B\x1b[B\r".into()),
                LoginPtyReply::Line("ChatGPT Codex".into()),
                LoginPtyReply::Raw("\r".into()),
            ]
        );

        // 2. When the target provider is already active on screen 1, select immediately and
        //    suppress the subsequent `Search all providers...` row completely.
        let mut launch2 = prepare_login_with_sources(
            "chatgpt_codex",
            "oauth",
            &BTreeMap::new(),
            &empty_sec,
            None,
        )
        .unwrap();
        let mut resp2 = launch2.pty_responder.take().unwrap();
        let replies2 = feed_responder(
            resp2.as_mut(),
            &[
                "◆  What would you like to configure?",
                "│  ● Configure Providers",
                "◇  What would you like to configure?",
                "◆  Which model provider should we use?",
                "│  ● ChatGPT Codex (Use your ChatGPT Plus/Pro subscription)",
                "│  ○ Anthropic",
                "│  ○ Search all providers...",
            ],
        );
        assert_eq!(
            replies2,
            vec![
                LoginPtyReply::Raw("\r".into()),
                LoginPtyReply::Raw("\r".into()),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn goose_responder_handles_databricks_relogin_spinner_prefix_and_model_picker_shapes() {
        let dir = std::env::temp_dir().join(format!("yi-goose-resp2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty_sec = dir.join("secrets.yaml");

        // 1. Databricks OAuth re-login (existing HOST, no PAT), followed by >20 models
        //    (`Filtering models` + spinner-prefixed `Start a new search...`) + thinking effort.
        let mut ans = BTreeMap::new();
        ans.insert("host".into(), "https://new.azuredatabricks.net".into());
        let mut launch =
            prepare_login_with_sources("databricks", "oauth", &ans, &empty_sec, None).unwrap();
        let mut resp = launch.pty_responder.take().unwrap();
        let replies = feed_responder(
            resp.as_mut(),
            &[
                "◆  What would you like to configure?",
                "◇  What would you like to configure?",
                "◆  Which model provider should we use?",
                "│  ● Databricks (Models on Databricks AI Gateway)",
                "│  ○ Search all providers...",
                "●  DATABRICKS_HOST is already configured",
                "◆  Would you like to update this value?",
                "◇  Would you like to update this value?",
                "◆  Enter new value for DATABRICKS_HOST",
                "◆  Enter new value for DATABRICKS_HOST", // character redraw must not resend
                "◇  Enter new value for DATABRICKS_HOST",
                "◆  Would you like to set DATABRICKS_TOKEN?",
                "◇  Would you like to set DATABRICKS_TOKEN?",
                "◆  Would you like to configure advanced settings?",
                "◇  Would you like to configure advanced settings?",
                "◆  Filtering models, press Enter to search",
                "◇  Filtering models, press Enter to search",
                "◒  Attempting to fetch supported models... ◆  Enter a model from that provider:",
                "│  ● Start a new search...",
                "│  ○ databricks-claude-sonnet-4",
                "◒  Checking configuration... ◆  Select thinking effort:",
            ],
        );
        assert_eq!(
            replies,
            vec![
                LoginPtyReply::Raw("\r".into()),
                LoginPtyReply::Raw("\r".into()),
                LoginPtyReply::Raw("y".into()),
                LoginPtyReply::Line("https://new.azuredatabricks.net".into()),
                LoginPtyReply::Raw("n".into()),
                LoginPtyReply::Raw("n".into()),
                LoginPtyReply::Raw("\r".into()),
                LoginPtyReply::Raw("\x1b[B\r".into()),
                LoginPtyReply::Raw("\r".into()),
            ]
        );

        // 2. Single-model / <=20-model provider with inline spinner prefix before `◆ Select a model:`
        //    highlights a real model directly -> must match `◆ Select a model:` and confirm row 0
        //    with `\r` instead of hanging or stepping onto `Enter a model not listed...`.
        let mut launch_small =
            prepare_login_with_sources("kimi_code", "device", &BTreeMap::new(), &empty_sec, None)
                .unwrap();
        let mut resp_small = launch_small.pty_responder.take().unwrap();
        let replies_small = feed_responder(
            resp_small.as_mut(),
            &[
                "◆  Which model provider should we use?",
                "│  ● Kimi Code (Kimi Code AI models)",
                "◒  Attempting to fetch supported models... ◇  Model fetch complete │ ◐  Attempting to fetch supported models... ◆  Select a model:",
                "│  ● kimi-for-coding",
                "│  ○ Enter a model not listed...",
            ],
        );
        assert_eq!(
            replies_small,
            vec![
                LoginPtyReply::Raw("\r".into()),
                LoginPtyReply::Raw("\r".into()),
            ]
        );

        // 3. Defense-in-depth: if an OS-keyring DATABRICKS_TOKEN surfaces during configure,
        //    responder aborts with Ctrl-C instead of replying `n` (which would skip OAuth),
        //    and inspect_login_line records a clear conflict message not overwritten by `■`.
        let mut launch_kr =
            prepare_login_with_sources("databricks", "oauth", &ans, &empty_sec, None).unwrap();
        let mut resp_kr = launch_kr.pty_responder.take().unwrap();
        let replies_kr = feed_responder(
            resp_kr.as_mut(),
            &[
                "◆  Which model provider should we use?",
                "│  ● Databricks (Models on Databricks AI Gateway)",
                "●  DATABRICKS_TOKEN is already configured",
                "◆  Would you like to update this value?",
            ],
        );
        assert_eq!(
            replies_kr,
            vec![
                LoginPtyReply::Raw("\r".into()),
                LoginPtyReply::Raw("\x03".into()),
            ]
        );
        let act = inspect_login_line(
            "●  DATABRICKS_TOKEN is already configured",
            "●  databricks_token is already configured",
            false,
        );
        assert!(act
            .input_error
            .as_deref()
            .is_some_and(|m| m.contains("DATABRICKS_TOKEN")));
        let act_cancel = inspect_login_line(
            "■  Would you like to update this value?",
            "■  would you like to update this value?",
            false,
        );
        assert!(act_cancel.input_error.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_api_keys_do_not_hide_oauth_and_cancelled_databricks_is_not_connected() {
        let dir = std::env::temp_dir().join(format!("yi-goose-oauth-coexist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("kimicode")).unwrap();
        std::fs::write(
            dir.join("kimicode").join("token.json"),
            r#"{"access_token":"kimi-oauth-tok"}"#,
        )
        .unwrap();
        let cfg = dir.join("config.yaml");
        let sec = dir.join("secrets.yaml");
        let vault = dir.join("credentials.json");

        // Save Vault API keys for kimi_code and databricks, plus cancelled Databricks host only.
        save_key_at(&cfg, &sec, &vault, "kimi_code", "sk-kimi-vault-key", Some("Work Key"), true)
            .unwrap();
        save_key_at(&cfg, &sec, &vault, "databricks", "dapi-vault-pat", Some("DB PAT"), true)
            .unwrap();
        // Bare DATABRICKS_HOST written before OAuth cancellation (GOOSE_PROVIDER is still kimi_code,
        // no databricks/oauth cache) must NOT report oauth:databricks as connected.
        update_flat_yaml_file(
            &cfg,
            &[("DATABRICKS_HOST", Some("https://cancelled.azuredatabricks.net"))],
            false,
            false,
        )
        .unwrap();

        let creds = read_all_credentials(&dir, &sec, &vault).unwrap();
        assert!(
            creds.iter().any(|c| c.provider_id == "kimi_code" && c.auth_type == "key"),
            "vault key for kimi_code must be listed"
        );
        assert!(
            creds.iter().any(|c| c.id == "oauth:kimi_code" && c.auth_type == "oauth"),
            "vault key must not hide file-backed OAuth credential for kimi_code"
        );
        assert!(
            !creds.iter().any(|c| c.id == "oauth:databricks"),
            "bare DATABRICKS_HOST from cancelled OAuth must not surface as connected"
        );

        // Removing oauth:kimi_code must preserve the active Vault API key in secrets.yaml.
        remove_credential_at(&dir, &sec, &vault, "kimi_code", "oauth:kimi_code").unwrap();
        assert_eq!(
            read_yaml_file(&sec).get("KIMI_CODE_TOKEN").map(String::as_str),
            Some("sk-kimi-vault-key")
        );

        // Once a real Databricks OAuth cache file exists, oauth:databricks surfaces alongside the Vault PAT.
        std::fs::create_dir_all(dir.join("databricks").join("oauth")).unwrap();
        std::fs::write(
            dir.join("databricks").join("oauth").join("token.json"),
            r#"{"access_token":"db-oauth-tok"}"#,
        )
        .unwrap();
        let creds_after = read_all_credentials(&dir, &sec, &vault).unwrap();
        assert!(creds_after.iter().any(|c| c.id == "oauth:databricks" && c.auth_type == "oauth"));
        assert!(creds_after
            .iter()
            .any(|c| c.provider_id == "databricks" && c.auth_type == "key"));

        // Copilot OAuth token in secrets.yaml also surfaces alongside a distinct Vault PAT.
        save_key_at(
            &cfg,
            &sec,
            &vault,
            "github_copilot",
            "ghp_vault_pat_token_1234",
            Some("Copilot PAT"),
            true,
        )
        .unwrap();
        update_flat_yaml_file(
            &sec,
            &[("GITHUB_COPILOT_TOKEN", Some("gho_oauth_device_token_5678"))],
            true,
            true,
        )
        .unwrap();
        let creds_cop = read_all_credentials(&dir, &sec, &vault).unwrap();
        assert!(creds_cop
            .iter()
            .any(|c| c.id == "secrets:github_copilot" && c.auth_type == "oauth"));
        assert!(creds_cop
            .iter()
            .any(|c| c.provider_id == "github_copilot" && c.auth_type == "key"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn surfaces_and_removes_all_goose_file_backed_oauth_tokens_and_databricks_host() {
        let dir = std::env::temp_dir().join(format!("yi-goose-oauth-all-{}", uuid::Uuid::new_v4()));
        for (sub, fname, content) in [
            ("gemini_oauth", "tokens.json", r#"{"access_token":"gem-tok","email":"dev@example.com"}"#),
            ("xai_oauth", "tokens.json", r#"{"access_token":"xai-tok"}"#),
            ("kimicode", "token.json", r#"{"access_token":"kimi-tok"}"#),
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
            std::fs::write(dir.join(sub).join(fname), content).unwrap();
        }
        // Goose 1.63 writes `active_provider: databricks` (migrating away from `GOOSE_PROVIDER`).
        std::fs::write(
            dir.join("config.yaml"),
            "active_provider: databricks\nDATABRICKS_HOST: https://adb-123.azuredatabricks.net\n",
        )
        .unwrap();
        let sec = dir.join("secrets.yaml");
        let vault = dir.join("credentials.json");

        let parsed_cfg = read_yaml_file(&dir.join("config.yaml"));
        assert_eq!(config_active_provider(&parsed_cfg), Some("databricks"));

        let creds = read_all_credentials(&dir, &sec, &vault).unwrap();
        assert!(creds.iter().any(|c| c.id == "oauth:gemini_oauth" && c.label == "dev@example.com"));
        assert!(creds.iter().any(|c| c.id == "oauth:xai_oauth" && c.auth_type == "oauth"));
        assert!(creds.iter().any(|c| c.id == "oauth:kimi_code" && c.auth_type == "oauth"));
        assert!(creds
            .iter()
            .any(|c| c.id == "oauth:databricks" && c.label == "https://adb-123.azuredatabricks.net"));

        for (pid, cid) in [
            ("gemini_oauth", "oauth:gemini_oauth"),
            ("xai_oauth", "oauth:xai_oauth"),
            ("kimi_code", "oauth:kimi_code"),
            ("databricks", "oauth:databricks"),
        ] {
            remove_credential_at(&dir, &sec, &vault, pid, cid).unwrap();
        }
        assert!(read_all_credentials(&dir, &sec, &vault).unwrap().is_empty());
        let after_cfg = read_yaml_file(&dir.join("config.yaml"));
        assert!(
            after_cfg.get("active_provider").is_none(),
            "removing oauth:databricks must clear active_provider: databricks"
        );
        assert!(after_cfg.get("DATABRICKS_HOST").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
