//! OpenCode multi-provider credential storage (`opencode.db` + `opencode auth` CLI) and login hooks.

use crate::adapters::acp::opencode::opencode_db_path;
use crate::provider_auth::{
    detected_env_vars_from_catalog, mask_key, provider_display_name_in_catalog, run_provider_cli,
    summarize_credentials, validate_cli_token, ActiveOAuthToken, LoginOutputAction,
    ProviderLoginLaunch, DEFAULT_PROVIDER_CLI_TIMEOUT, MAX_IMPORT_BYTES,
};
use anyhow::{bail, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use yi_proto::{
    error_codes, AccountLoginUpdate, AgentId, AppError, DaemonSettings,
    ProviderAuthField, ProviderAuthMethod, ProviderAuthSummary, ProviderAuthUiHints,
    ProviderCatalogEntry, ProviderCredentialView, ToolKind,
};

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
pub(crate) fn opencode_catalog() -> Vec<ProviderCatalogEntry> {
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

fn provider_display_name(provider_id: &str) -> String {
    provider_display_name_in_catalog(&opencode_catalog(), provider_id)
}

/// Read stored OpenCode credentials from a specific SQLite database path (read-only).
pub(crate) fn read_opencode_credentials(db_path: &Path) -> Vec<ProviderCredentialView> {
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

/// Read the active OAuth access token for a specific OpenCode provider from `opencode.db` (read-only).
/// Only inspects active credentials (`active != 0`) so switching to an API key never falls back to an inactive OAuth token.
pub(crate) fn read_active_oauth_token(db_path: &Path, provider_id: &str) -> Option<ActiveOAuthToken> {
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

pub(crate) fn opencode_detected_env_vars() -> Vec<String> {
    detected_env_vars_from_catalog(&opencode_catalog())
}

pub(crate) fn opencode_tool_summary_from_db(db_path: &Path) -> (usize, Option<String>) {
    summarize_credentials(&read_opencode_credentials(db_path))
}

pub(crate) fn summary_counts() -> (usize, Option<String>) {
    let Some(db) = opencode_db_path() else {
        return (0, None);
    };
    opencode_tool_summary_from_db(&db)
}

fn resolve_opencode(settings: &DaemonSettings) -> Result<PathBuf> {
    crate::tools::resolve_agent_binary(crate::agents::opencode::ID, crate::agents::opencode::BINARY_NAMES, settings).ok_or_else(|| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "account.executableNotFound",
            "Executable for opencode not found",
        )
        .param("tool", crate::agents::opencode::ID)
        .into()
    })
}

fn run_opencode_cli(program: &Path, args: &[&str], stdin_data: Option<&[u8]>) -> Result<String> {
    run_provider_cli(
        crate::agents::opencode::ID,
        program,
        args,
        stdin_data,
        DEFAULT_PROVIDER_CLI_TIMEOUT,
    )
}

pub(crate) fn validate_import_bundle(bundle: &str) -> Result<(String, usize)> {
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

pub(crate) fn list(logins: Vec<AccountLoginUpdate>) -> Result<ProviderAuthSummary> {
    let catalog = opencode_catalog();
    let detected_env_vars = detected_env_vars_from_catalog(&catalog);
    let credentials = opencode_db_path()
        .map(|db| read_opencode_credentials(&db))
        .unwrap_or_default();
    Ok(ProviderAuthSummary {
        agent: Some(AgentId::builtin(crate::agents::opencode::ID)),
        tool: ToolKind::Opencode,
        credentials,
        catalog,
        detected_env_vars,
        logins,
        ui_hints: Some(ProviderAuthUiHints {
            empty_desc_key: Some("providerEmptyDesc".into()),
            import_placeholder_key: Some("providerImportPlaceholder".into()),
            cli_login_command: Some("opencode auth login {provider}".into()),
        }),
    })
}

pub(crate) fn save_key(
    settings: &DaemonSettings,
    provider_id: &str,
    api_key: &str,
    label: Option<&str>,
    active: bool,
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
        run_opencode_cli(&prog, &["auth", "switch", &pid, &cred_id], None)?;
    }
    Ok(())
}

pub(crate) fn switch_credential(
    settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    let cid = validate_cli_token(credential_id, "credentialId")?;
    let prog = resolve_opencode(settings)?;
    run_opencode_cli(&prog, &["auth", "switch", &pid, &cid], None)?;
    Ok(())
}

pub(crate) fn remove_credential(
    settings: &DaemonSettings,
    provider_id: &str,
    credential_id: &str,
) -> Result<()> {
    let pid = validate_cli_token(provider_id, "providerId")?;
    let cid = validate_cli_token(credential_id, "credentialId")?;
    let prog = resolve_opencode(settings)?;
    run_opencode_cli(&prog, &["auth", "logout", &pid, &cid], None)?;
    Ok(())
}

pub(crate) fn export_credentials(
    settings: &DaemonSettings,
    provider_id: Option<&str>,
) -> Result<String> {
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

pub(crate) fn import_credentials(settings: &DaemonSettings, bundle: &str) -> Result<usize> {
    let (normalized, count) = validate_import_bundle(bundle)?;
    let prog = resolve_opencode(settings)?;
    run_opencode_cli(&prog, &["auth", "import"], Some(normalized.as_bytes()))?;
    Ok(count)
}

pub(crate) fn prepare_login(
    provider_id: &str,
    method: &str,
    answers: &BTreeMap<String, String>,
) -> Result<ProviderLoginLaunch> {
    let mut args = vec![
        "auth".into(),
        "login".into(),
        provider_id.into(),
        "--method".into(),
        method.into(),
    ];
    let mut consumed: Vec<&str> = Vec::new();
    if provider_id == "github-copilot" && method == "device" {
        consumed.push("enterpriseUrl");
        consumed.push("deploymentType");
        let ent = answers
            .get("enterpriseUrl")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        if let Some(url) = ent {
            args.push("--answer".into());
            args.push("deploymentType=enterprise".into());
            args.push("--answer".into());
            args.push(format!("enterpriseUrl={url}"));
        } else {
            args.push("--answer".into());
            args.push("deploymentType=github.com".into());
        }
    } else if provider_id == "gitlab" && method == "pkce" {
        consumed.push("instanceUrl");
        let url = answers
            .get("instanceUrl")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("https://gitlab.com");
        args.push("--answer".into());
        args.push(format!("instanceUrl={url}"));
    }
    for (k, v) in answers {
        if consumed.iter().any(|c| *c == k) {
            continue;
        }
        let val = v.trim();
        if !val.is_empty() {
            args.push("--answer".into());
            args.push(format!("{k}={val}"));
        }
    }
    Ok(ProviderLoginLaunch {
        args,
        auto_answers: Vec::new(),
    })
}

pub(crate) fn inspect_login_line(clean: &str, low: &str, has_code: bool) -> LoginOutputAction {
    let input_error = if clean.starts_with('■') {
        let msg = clean.trim_start_matches('■').trim();
        (!msg.is_empty()).then(|| msg.to_string())
    } else {
        None
    };
    let needs_manual_input = if !has_code && !clean.starts_with('◇') {
        Some(
            low.contains("paste")
                || low.contains("redirect url")
                || low.contains("callback url")
                || low.contains("redirected to"),
        )
    } else {
        Some(false)
    };
    LoginOutputAction {
        input_error,
        needs_manual_input,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        assert!(read_active_oauth_token(&db, "openai").is_none());

        let con = Connection::open(&db).unwrap();
        con.execute_batch(
            "UPDATE credential SET active = 0 WHERE id = 'c1'; UPDATE credential SET active = 1 WHERE id = 'c2';",
        )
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
    fn opencode_catalog_covers_inapp_oauth_without_terminal_fallback() {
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
    }
}
