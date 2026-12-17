//! Goose multi-provider credential storage (`config.yaml` + `secrets.yaml` + managed multi-key vault)
//! implementing `AgentProviderAuth`.

use crate::agents::common::chatgpt_wham::decode_jwt_chatgpt_claims;
use crate::agents::common::non_empty_str;
use crate::provider_auth::{
    detected_env_vars_from_catalog, format_provider_names_label, mask_key,
    provider_display_name_in_catalog, validate_cli_token, ActiveOAuthToken, LoginOutputAction,
    ProviderLoginLaunch, MAX_IMPORT_BYTES,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use yi_proto::{
    error_codes, AccountLoginUpdate, AgentId, AppError, DaemonSettings, ProviderAuthMethod,
    ProviderAuthSummary, ProviderAuthUiHints, ProviderCatalogEntry, ProviderCredentialView,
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

/// True when `secrets.yaml` holds file secrets and neither the launch `env` nor the host
/// environment explicitly set `GOOSE_DISABLE_KEYRING` (e.g. `GOOSE_DISABLE_KEYRING=false`).
pub(crate) fn should_disable_keyring(env: &BTreeMap<String, String>) -> bool {
    has_file_secrets()
        && !env.contains_key("GOOSE_DISABLE_KEYRING")
        && crate::tools::host_env_var("GOOSE_DISABLE_KEYRING").is_none()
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

/// Curated catalog of Goose 1.63 built-in providers and their secret / env variable mappings.
pub(crate) fn goose_catalog() -> Vec<ProviderCatalogEntry> {
    let key_method = || ProviderAuthMethod {
        id: "key".into(),
        kind: "apiKey".into(),
        label: "API Key".into(),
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
        entry("anthropic", "Anthropic", vec![key_method()], &["ANTHROPIC_API_KEY"]),
        entry("openai", "OpenAI", vec![key_method()], &["OPENAI_API_KEY"]),
        // ChatGPT Codex uses an interactive TUI (`goose configure`) and stores OAuth tokens
        // in `<config_dir>/chatgpt_codex/tokens.json` or `CHATGPT_CODEX_TOKEN`. Leaving methods
        // empty renders the terminal setup box directly with `goose configure`.
        entry("chatgpt_codex", "ChatGPT Codex", vec![], &["CHATGPT_CODEX_TOKEN"]),
        entry(
            "github_copilot",
            "GitHub Copilot",
            vec![key_method()],
            &["GITHUB_COPILOT_TOKEN", "COPILOT_GITHUB_TOKEN"],
        ),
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
        entry(
            "kimi_code",
            "Kimi Code",
            vec![key_method()],
            &["KIMI_CODE_TOKEN"],
        ),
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
        "google" => Some("gemini-2.5-pro"),
        "openrouter" => Some("anthropic/claude-sonnet-4"),
        "xai" => Some("grok-3"),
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

pub(crate) fn active_provider_name() -> Option<String> {
    if let Some(p) = crate::tools::host_env_var("GOOSE_PROVIDER")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(p);
    }
    let cfg = read_yaml_file(&goose_config_path());
    cfg.get("GOOSE_PROVIDER")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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

fn read_all_credentials(
    config_dir: &Path,
    secrets_path: &Path,
    vault_path: &Path,
) -> Result<Vec<ProviderCredentialView>> {
    let vault = read_vault(vault_path)?;
    let secrets = read_yaml_file(secrets_path);
    let secrets_mtime = std::fs::metadata(secrets_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut out = Vec::new();
    let mut covered_providers = std::collections::HashSet::new();

    for e in &vault.entries {
        covered_providers.insert(e.provider_id.clone());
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

    // Surface Goose 1.63 file-backed ChatGPT Codex OAuth tokens (`chatgpt_codex/tokens.json`).
    let codex_tokens = config_dir.join("chatgpt_codex").join("tokens.json");
    if !covered_providers.contains("chatgpt_codex") && codex_tokens.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&codex_tokens) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(tok) = parse_chatgpt_token_json(&v) {
                    let email = decode_jwt_chatgpt_claims(&tok.access).1.or_else(|| {
                        non_empty_str(&v["id_token"])
                            .and_then(|jwt| decode_jwt_chatgpt_claims(jwt).1)
                    });
                    let mtime = std::fs::metadata(&codex_tokens)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    covered_providers.insert("chatgpt_codex".to_string());
                    out.push(ProviderCredentialView {
                        id: "oauth:chatgpt_codex".into(),
                        provider_id: "chatgpt_codex".into(),
                        provider_name: provider_display_name("chatgpt_codex"),
                        label: email.unwrap_or_else(|| "ChatGPT Codex (OAuth)".into()),
                        auth_type: "oauth".into(),
                        method_id: None,
                        active: true,
                        key_preview: None,
                        updated_at: mtime,
                    });
                }
            }
        }
    }

    // Surface any pre-existing `secrets.yaml` keys that weren't created through Yi Console's vault.
    for entry in goose_catalog() {
        if covered_providers.contains(&entry.id) {
            continue;
        }
        let found = entry
            .env_vars
            .iter()
            .find_map(|k| secrets.get(k).map(|v| (k.as_str(), v.as_str())))
            .filter(|(_, v)| !v.trim().is_empty());
        if let Some((_, val)) = found {
            let auth_type = if entry.id == "chatgpt_codex" {
                "oauth"
            } else {
                "key"
            };
            out.push(ProviderCredentialView {
                id: format!("secrets:{}", entry.id),
                provider_id: entry.id.clone(),
                provider_name: entry.name.clone(),
                label: format!("{} (secrets.yaml)", entry.name),
                auth_type: auth_type.into(),
                method_id: None,
                active: true,
                key_preview: (auth_type == "key").then(|| mask_key(val)),
                updated_at: secrets_mtime,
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
    if cfg
        .get("GOOSE_PROVIDER")
        .is_some_and(|s| !s.trim().is_empty())
    {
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
        if credential_id != format!("oauth:{pid}") || pid != "chatgpt_codex" {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "account.notFound",
                format!("Credential {credential_id} not found"),
            )
            .param("id", credential_id));
        }
        let tokens_file = config_dir.join("chatgpt_codex").join("tokens.json");
        if tokens_file.is_file() {
            let _ = std::fs::remove_file(&tokens_file);
        }
        write_active_secret_for_provider(secrets_path, &pid, None)?;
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

pub(crate) fn prepare_login(
    _provider_id: &str,
    _method: &str,
    _answers: &BTreeMap<String, String>,
) -> Result<ProviderLoginLaunch> {
    // `goose configure` is an arrow-key TUI incompatible with paste-only device login dialogs.
    bail!(AppError::coded(
        error_codes::INVALID_PARAMS,
        "account.loginUnsupported",
        "Run `goose configure` in a terminal to complete interactive OAuth login for Goose.",
    ))
}

pub(crate) fn inspect_login_line(_clean: &str, _low: &str, _has_code: bool) -> LoginOutputAction {
    LoginOutputAction::default()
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
}
