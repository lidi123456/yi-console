//! TRAE multi-account driver (unified `TRAE_HOME`/`TRAECLI_HOME` isolated profiles,
//! Personal/Enterprise SSO login, and Enterprise PAT / `TRAECLI_HOST` accounts).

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

const PAT_FINGERPRINT_FILE: &str = ".yi-pat-fingerprint";
const SECRETS_DIR: &str = "secrets";
const AGE_AUTH_FILE: &str = "traecli_auth.age";
const AGE_HEADER_PREFIX: &[u8] = b"age-encryption.org/v1\n";
const AGE_HEADER_PREFIX_CRLF: &[u8] = b"age-encryption.org/v1\r\n";
/// Minimum age STREAM payload length (bytes after the `--- <mac>\n` header terminator) for a
/// non-empty encrypted TRAE CLI credential file.
///
/// An empty `SecretsFile` (`{"version":1,"secrets":{}}`, 26 bytes, left behind by `traecli logout`)
/// produces 58 bytes of STREAM payload (16-byte nonce + 26-byte ciphertext + 16-byte Poly1305 tag);
/// an empty `CODEX_AUTH: "{}"` entry (43 bytes) produces 75 bytes. Any real non-empty credential
/// object requires at least 85+ bytes of STREAM payload.
const MIN_NONEMPTY_AGE_PAYLOAD_BYTES: usize = 81;
const MAX_AGE_AUTH_FILE_BYTES: u64 = 1024 * 1024;

/// Complete set of TRAE credential, endpoint, and storage env vars cleared on isolated launches
/// and in-app logins so host environment settings cannot leak across accounts.
pub(crate) const ISOLATED_ENV_UNSET: &[&str] = &[
    "TRAECLI_PERSONAL_ACCESS_TOKEN",
    "TRAECLI_HOST",
    "TRAE_ACCESS_TOKEN",
    "TRAE_SQLITE_HOME",
    "TRAE_API_BASE_URL",
    "TRAE_PAT_BASE_URL",
    "TRAE_ENTERPRISE_CONSOLE_URL",
    "TRAECLI_BYTECLOUD_ACCESS_KEY_ID",
    "TRAECLI_BYTECLOUD_SECRET_ACCESS_KEY",
    "TRAECLI_BYTECLOUD_BEARER",
    "TRAECLI_BYTECLOUD_JWT",
    "TRAECLI_BYTECLOUD_SITE",
    "TRAE_SUPER_RELAY_API_KEY",
];

fn is_sensitive_trae_env_key(k: &str) -> bool {
    let u = k.to_ascii_uppercase();
    u.contains("KEY")
        || u.contains("TOKEN")
        || u.contains("SECRET")
        || u.contains("PASS")
        || u.contains("AUTH")
        || u.contains("BEARER")
        || u.contains("JWT")
}

/// Scrub only sensitive env values from diagnostic text while keeping non-secret troubleshooting
/// values such as `TRAE_HOME`, `TRAECLI_HOME`, and `TRAECLI_HOST` readable.
pub(crate) fn scrub_trae_secrets(text: &str, env: &BTreeMap<String, String>) -> String {
    if text.is_empty() || env.is_empty() {
        return text.to_string();
    }
    let secret_env: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| is_sensitive_trae_env_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    crate::acp_agents::scrub_secrets(text, &secret_env)
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

/// Resolve a nested regular file under `root`, rejecting symlinks on every intermediate
/// directory and on the target file itself.
fn real_nested_file(root: &Path, segments: &[&str]) -> Option<PathBuf> {
    let (file, dirs) = segments.split_last()?;
    let mut cur = root.to_path_buf();
    for dir in dirs {
        cur.push(dir);
        if !is_real_dir(&cur) {
            return None;
        }
    }
    cur.push(file);
    is_real_file(&cur).then_some(cur)
}

fn restrict_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Validate that `raw` is a syntactically valid age v1 ciphertext whose STREAM payload is large
/// enough to hold a non-empty `SecretsFile` credential entry (rejecting corrupt files as well as
/// the 208-byte empty `SecretsFile` left behind by `traecli logout`).
pub(crate) fn is_nonempty_age_auth_bytes(raw: &[u8]) -> bool {
    let after_ver = if let Some(rest) = raw.strip_prefix(AGE_HEADER_PREFIX) {
        rest
    } else if let Some(rest) = raw.strip_prefix(AGE_HEADER_PREFIX_CRLF) {
        rest
    } else {
        return false;
    };
    let mut pos = 0usize;
    while pos < after_ver.len() {
        let Some(rel_nl) = after_ver[pos..].iter().position(|&b| b == b'\n') else {
            return false;
        };
        let line = &after_ver[pos..pos + rel_nl];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let next_pos = pos + rel_nl + 1;
        if line.starts_with(b"--- ") && line.len() > 4 {
            let payload_len = after_ver.len() - next_pos;
            return payload_len >= MIN_NONEMPTY_AGE_PAYLOAD_BYTES;
        }
        pos = next_pos;
    }
    false
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

fn read_nonempty_age_auth_bytes(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_AGE_AUTH_FILE_BYTES {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    is_nonempty_age_auth_bytes(&raw).then_some(raw)
}

fn has_nonempty_age_auth(path: &Path) -> bool {
    read_nonempty_age_auth_bytes(path).is_some()
}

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
                env: Some("TRAECLI_HOST".into()),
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

/// Report real credential files under `~/.trae/cli/{auth.json,secrets/traecli_auth.age}`
/// (current layout) and `~/.trae/{auth.json,secrets/traecli_auth.age}` (legacy fallback) with
/// home-relative keys (never non-credential `traecli.toml`), preventing false `logged_in: true`
/// reports and ensuring host snapshot restore targets all layouts.
pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    vec![
        (
            ".trae/cli/auth.json".into(),
            home_dir.join(".trae").join("cli").join("auth.json"),
        ),
        (
            ".trae/cli/secrets/traecli_auth.age".into(),
            home_dir
                .join(".trae")
                .join("cli")
                .join(SECRETS_DIR)
                .join(AGE_AUTH_FILE),
        ),
        (
            ".trae/auth.json".into(),
            home_dir.join(".trae").join("auth.json"),
        ),
        (
            ".trae/secrets/traecli_auth.age".into(),
            home_dir
                .join(".trae")
                .join(SECRETS_DIR)
                .join(AGE_AUTH_FILE),
        ),
    ]
}

fn map_login_method_to_plan(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "trae_personal_browser" | "personal_browser" | "personal" => Some("personal".to_string()),
        "trae_tob_password"
        | "trae_tob_issued_token"
        | "trae_tob_browser"
        | "trae_tob_pat"
        | "tob_browser"
        | "enterprise" => Some("enterprise".to_string()),
        "trae_browser"
        | "byte_dance_sso_browser"
        | "bytedance_sso_device"
        | "byte_cloud_service_account"
        | "git_codebase" => Some("employee".to_string()),
        _ => Some(trimmed.to_string()),
    }
}

pub(crate) fn parse_auth_json_identity(raw: &str) -> AccountIdentity {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return AccountIdentity::default();
    };
    let mut id = AccountIdentity::default();

    id.email = non_empty_str(&v["trae"]["user_email"])
        .or_else(|| non_empty_str(&v["user_email"]))
        .or_else(|| non_empty_str(&v["email"]))
        .or_else(|| non_empty_str(&v["user"]["email"]))
        .or_else(|| non_empty_str(&v["trae"]["email"]))
        .or_else(|| non_empty_str(&v["display_name"]))
        .or_else(|| non_empty_str(&v["displayName"]))
        .or_else(|| non_empty_str(&v["trae"]["display_name"]))
        .or_else(|| non_empty_str(&v["trae"]["displayName"]))
        .map(str::to_string);

    id.account_key = non_empty_str(&v["trae"]["user_id"])
        .or_else(|| non_empty_str(&v["trae"]["userId"]))
        .or_else(|| non_empty_str(&v["user_id"]))
        .or_else(|| non_empty_str(&v["userId"]))
        .or_else(|| non_empty_str(&v["tokens"]["account_id"]))
        .map(str::to_string);

    id.plan = non_empty_str(&v["account_kind"])
        .or_else(|| non_empty_str(&v["accountKind"]))
        .or_else(|| non_empty_str(&v["trae"]["account_kind"]))
        .or_else(|| non_empty_str(&v["trae"]["accountKind"]))
        .or_else(|| non_empty_str(&v["plan_type"]))
        .or_else(|| non_empty_str(&v["planType"]))
        .map(str::to_string)
        .or_else(|| {
            non_empty_str(&v["trae"]["login_method"])
                .or_else(|| non_empty_str(&v["login_method"]))
                .and_then(map_login_method_to_plan)
        });

    // Only inspect JWT claims for non-sensitive identity attributes; never store raw tokens or
    // private keys in `AccountIdentity`.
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
        id.account_key = non_empty_str(&v["trae"]["account_fingerprint"]).map(str::to_string);
    }
    if id.account_key.is_none() {
        id.account_key = id.email.clone();
    }
    id
}

fn profile_auth_path(dir: &Path) -> Option<PathBuf> {
    if let Some(primary) =
        real_nested_file(dir, &["auth.json"]).filter(|p| has_nonempty_auth_json(p))
    {
        return Some(primary);
    }
    // When root holds active encrypted `secrets/traecli_auth.age`, do not fall back to
    // superseded legacy `cli/auth.json` (which would surface stale identity or wrong login plan).
    if real_nested_file(dir, &[SECRETS_DIR, AGE_AUTH_FILE])
        .is_some_and(|p| has_nonempty_age_auth(&p))
    {
        return None;
    }
    real_nested_file(dir, &["cli", "auth.json"]).filter(|p| has_nonempty_auth_json(p))
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    profile_auth_path(dir)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|raw| parse_auth_json_identity(&raw))
        .unwrap_or_default()
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    use base64::Engine;
    for key in [".trae/cli/auth.json", ".trae/auth.json", "auth.json"] {
        let Some(b64) = snap.files.get(key) else {
            continue;
        };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            continue;
        };
        let Ok(raw) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if !val.as_object().is_some_and(|m| !m.is_empty()) {
            continue;
        }
        let ident = parse_auth_json_identity(raw);
        if ident.email.is_some()
            || ident.account_key.is_some()
            || ident.plan.is_some()
            || ident.workspace.is_some()
        {
            return ident;
        }
    }
    AccountIdentity::default()
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &[
        "TRAECLI_PERSONAL_ACCESS_TOKEN",
        "TRAECLI_HOST",
        "TRAE_HOME",
        "TRAECLI_HOME",
    ]
}

pub(crate) fn probe_native_status(
    mgr: &AccountManager,
    accounts: &[StoredAccount],
) -> ToolNativeStatus {
    let env_override = mgr.present_env_overrides(native_env_override_vars());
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
    let host_auth = find_host_trae_auth(mgr);
    let has_local_oauth = host_auth.is_some();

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

    match host_auth {
        Some(HostTraeAuth::Plaintext { raw, .. }) => {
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
        Some(HostTraeAuth::EncryptedAge { sha256, .. }) => {
            let matched_acc = find_matching_encrypted_account(mgr, accounts, &sha256);
            return ToolNativeStatus {
                logged_in: true,
                auth_method: Some("oauth".into()),
                email: matched_acc.and_then(|a| a.identity.email.clone()),
                plan: matched_acc.and_then(|a| a.identity.plan.clone()),
                env_override,
                matched_account_id: matched_acc.map(|a| a.id.clone()),
                env_api_key_matched_id: None,
                has_local_oauth: true,
                detail: None,
                detail_i18n: None,
                actual: None,
            };
        }
        None => {}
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

fn pat_credential_fingerprint(api_key: &str, base_url: &str) -> String {
    use sha2::{Digest, Sha256};
    let key = api_key.trim();
    let base = base_url.trim();
    let mut h = Sha256::new();
    h.update(b"trae-pat-v1\0");
    h.update((key.len() as u64).to_le_bytes());
    h.update(key.as_bytes());
    h.update((base.len() as u64).to_le_bytes());
    h.update(base.as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn sync_pat_credential_cache(
    profile_home: &Path,
    cfg: &yi_proto::ApiKeyConfig,
    invalidate_if_missing: bool,
) {
    let current = pat_credential_fingerprint(&cfg.api_key, &cfg.base_url);
    let fp_path = profile_home.join(PAT_FINGERPRINT_FILE);
    let existing = is_real_file(&fp_path)
        .then(|| std::fs::read_to_string(&fp_path).ok())
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if existing.as_deref() == Some(current.as_str()) {
        return;
    }

    if existing.is_some() || invalidate_if_missing {
        for segs in [
            &["auth.json"][..],
            &["cli", "auth.json"][..],
            &[SECRETS_DIR, AGE_AUTH_FILE][..],
            &["cli", SECRETS_DIR, AGE_AUTH_FILE][..],
        ] {
            if let Some(p) = real_nested_file(profile_home, segs) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    if !std::fs::symlink_metadata(&fp_path).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = atomic_write_restricted(&fp_path, format!("{current}\n").as_bytes());
    }
}

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let home = mgr.profile_home(&acc.agent, &acc.id);
    let _ = std::fs::create_dir_all(&home);
    sync_host_skill_links(&host_trae_home(mgr), &home);
    let _ = ensure_trae_profile_config(&home);
    normalize_profile_layout(&home);

    if acc.auth_kind == AccountAuthKind::ApiKey {
        if let Some(cfg) = &acc.api_config {
            sync_pat_credential_cache(&home, cfg, false);
        }
    }

    let home_str = home.display().to_string();
    let mut env = BTreeMap::new();
    env.insert("TRAE_HOME".into(), home_str.clone());
    env.insert("TRAECLI_HOME".into(), home_str);

    let mut auth_method = None;
    let mut env_unset: Vec<String> = ISOLATED_ENV_UNSET.iter().map(|s| (*s).to_string()).collect();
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
                env.insert("TRAECLI_HOST".into(), base.to_string());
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
    normalize_profile_layout(staging_dir);
    ensure_trae_profile_config(staging_dir)?;
    Ok(())
}

fn is_enterprise_profile(dir: &Path) -> bool {
    let plan = parse_profile_dir_identity(dir).plan.or_else(|| {
        // Encrypted `secrets/traecli_auth.age` profiles cannot be read in plaintext; fall back
        // to the account's cached `quota.json` populated by `traecli app-server` `account/read`.
        let quota_path = dir.parent()?.join("quota.json");
        let raw = is_real_file(&quota_path)
            .then(|| std::fs::read_to_string(&quota_path).ok())
            .flatten()?;
        let v: Value = serde_json::from_str(&raw).ok()?;
        non_empty_str(&v["account"]["plan"]).map(str::to_string)
    });
    plan.as_deref().is_some_and(|p| {
        let low = p.to_ascii_lowercase();
        low.contains("enterprise") || low.contains("tob") || low.contains("sso")
    })
}

pub(crate) fn login_command(mode: &str, staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        let _ = std::fs::create_dir_all(dir);
        let dir_str = dir.display().to_string();
        env_set.push(("TRAE_HOME".into(), dir_str.clone()));
        env_set.push(("TRAECLI_HOME".into(), dir_str));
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
        env_unset: ISOLATED_ENV_UNSET.iter().map(|s| (*s).to_string()).collect(),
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

#[derive(Default)]
struct TomlLexState {
    in_ml_basic: bool,
    in_ml_literal: bool,
    bracket_depth: usize,
    brace_depth: usize,
}

impl TomlLexState {
    fn is_ground(&self) -> bool {
        !self.in_ml_basic
            && !self.in_ml_literal
            && self.bracket_depth == 0
            && self.brace_depth == 0
    }

    fn scan_fragment(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        let mut in_basic = false;
        let mut in_literal = false;
        let mut escaped = false;

        while i < len {
            if self.in_ml_basic {
                if escaped {
                    escaped = false;
                    i += 1;
                    continue;
                }
                if bytes[i] == b'\\' {
                    escaped = true;
                    i += 1;
                    continue;
                }
                if i + 2 < len && &bytes[i..i + 3] == b"\"\"\"" {
                    let mut q = i;
                    while q < len && bytes[q] == b'"' {
                        q += 1;
                    }
                    self.in_ml_basic = false;
                    i = q;
                    continue;
                }
                i += 1;
                continue;
            }

            if self.in_ml_literal {
                if i + 2 < len && &bytes[i..i + 3] == b"'''" {
                    let mut q = i;
                    while q < len && bytes[q] == b'\'' {
                        q += 1;
                    }
                    self.in_ml_literal = false;
                    i = q;
                    continue;
                }
                i += 1;
                continue;
            }

            if in_basic {
                if escaped {
                    escaped = false;
                } else if bytes[i] == b'\\' {
                    escaped = true;
                } else if bytes[i] == b'"' {
                    in_basic = false;
                }
                i += 1;
                continue;
            }

            if in_literal {
                if bytes[i] == b'\'' {
                    in_literal = false;
                }
                i += 1;
                continue;
            }

            match bytes[i] {
                b'#' => break,
                b'"' => {
                    if i + 2 < len && &bytes[i..i + 3] == b"\"\"\"" {
                        self.in_ml_basic = true;
                        i += 3;
                    } else {
                        in_basic = true;
                        i += 1;
                    }
                }
                b'\'' => {
                    if i + 2 < len && &bytes[i..i + 3] == b"'''" {
                        self.in_ml_literal = true;
                        i += 3;
                    } else {
                        in_literal = true;
                        i += 1;
                    }
                }
                b'[' => {
                    self.bracket_depth += 1;
                    i += 1;
                }
                b']' => {
                    self.bracket_depth = self.bracket_depth.saturating_sub(1);
                    i += 1;
                }
                b'{' => {
                    self.brace_depth += 1;
                    i += 1;
                }
                b'}' => {
                    self.brace_depth = self.brace_depth.saturating_sub(1);
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }
}

/// Parse a top-level (non-dotted) TOML key and return `(decoded_key, rhs_after_eq, is_bare_key)`.
fn parse_toml_top_key(trimmed: &str) -> Option<(String, &str, bool)> {
    let (key, rest, is_bare) = if let Some(after_open) = trimmed.strip_prefix('"') {
        let mut escaped = false;
        let mut end = None;
        for (idx, ch) in after_open.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end = Some(idx);
                break;
            }
        }
        let close = end?;
        let raw_quoted = &trimmed[..close + 2];
        let decoded = serde_json::from_str::<String>(raw_quoted)
            .unwrap_or_else(|_| after_open[..close].to_string());
        (decoded, &after_open[close + 1..], false)
    } else if let Some(after_open) = trimmed.strip_prefix('\'') {
        let close = after_open.find('\'')?;
        (
            after_open[..close].to_string(),
            &after_open[close + 1..],
            false,
        )
    } else {
        let bytes = trimmed.as_bytes();
        let mut end = 0;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
        {
            end += 1;
        }
        if end == 0 {
            return None;
        }
        (trimmed[..end].to_string(), &trimmed[end..], true)
    };

    let after_ws = rest.trim_start_matches([' ', '\t']);
    let rhs = after_ws.strip_prefix('=')?;
    Some((key, rhs, is_bare))
}

fn parse_toml_single_line_str(rhs: &str) -> Option<String> {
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
    if val.starts_with("\"\"\"") || val.starts_with("'''") {
        return None;
    }
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        Some(
            serde_json::from_str::<String>(val)
                .unwrap_or_else(|_| val[1..val.len() - 1].to_string()),
        )
    } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        Some(val[1..val.len() - 1].to_string())
    } else {
        None
    }
}

/// Ensure `<profile_home>/traecli.toml` sets top-level `cli_auth_credentials_store = "file"`,
/// removes duplicate top-level copies of that key, removes invalid legacy top-level `base_url`
/// entries while preserving `[section]` tables verbatim, and avoids rewriting unchanged files.
pub(crate) fn ensure_trae_profile_config(profile_home: &Path) -> Result<()> {
    const DESIRED_STORE_LINE: &str = r#"cli_auth_credentials_store = "file""#;

    let toml_path = profile_home.join("traecli.toml");
    let existing = match std::fs::read_to_string(&toml_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            atomic_write_restricted(&toml_path, format!("{DESIRED_STORE_LINE}\n").as_bytes())?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };

    let body = existing.strip_prefix('\u{feff}').unwrap_or(&existing);
    let eol = if body.contains("\r\n") { "\r\n" } else { "\n" };

    let mut out: Vec<String> = Vec::new();
    let mut lex = TomlLexState::default();
    let mut in_top = true;
    let mut wrote_store = false;
    let mut skip_continuation = false;

    for line in body.lines() {
        if !in_top {
            out.push(line.to_string());
            continue;
        }

        if !lex.is_ground() {
            lex.scan_fragment(line);
            if skip_continuation {
                if lex.is_ground() {
                    skip_continuation = false;
                }
                continue;
            }
            out.push(line.to_string());
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push(line.to_string());
            continue;
        }

        if trimmed.starts_with('[') {
            if !wrote_store {
                let insert_at = out
                    .iter()
                    .rposition(|l| !l.trim().is_empty())
                    .map(|i| i + 1)
                    .unwrap_or(0);
                out.insert(insert_at, DESIRED_STORE_LINE.to_string());
                wrote_store = true;
            }
            in_top = false;
            out.push(line.to_string());
            continue;
        }

        if let Some((key, rhs, is_bare)) = parse_toml_top_key(trimmed) {
            lex.scan_fragment(rhs);
            let single_line = lex.is_ground();

            if key == "cli_auth_credentials_store" {
                if !wrote_store {
                    wrote_store = true;
                    if is_bare
                        && single_line
                        && parse_toml_single_line_str(rhs).as_deref() == Some("file")
                    {
                        out.push(line.to_string());
                    } else {
                        out.push(DESIRED_STORE_LINE.to_string());
                        skip_continuation = !single_line;
                    }
                } else {
                    skip_continuation = !single_line;
                }
                continue;
            }

            if key == "base_url" {
                skip_continuation = !single_line;
                continue;
            }

            out.push(line.to_string());
            continue;
        }

        lex.scan_fragment(line);
        out.push(line.to_string());
    }

    if !wrote_store {
        out.push(DESIRED_STORE_LINE.to_string());
    }

    let mut updated = out.join(eol);
    updated.push_str(eol);
    if updated != existing {
        atomic_write_restricted(&toml_path, updated.as_bytes())?;
    }
    Ok(())
}

fn read_traecli_toml_base_url(toml_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(toml_path).ok()?;
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut lex = TomlLexState::default();

    for line in body.lines() {
        if !lex.is_ground() {
            lex.scan_fragment(line);
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        if let Some((key, rhs, _)) = parse_toml_top_key(trimmed) {
            lex.scan_fragment(rhs);
            if key == "base_url" && lex.is_ground() {
                if let Some(clean) = parse_toml_single_line_str(rhs) {
                    let clean = clean.trim();
                    if !clean.is_empty() {
                        return Some(clean.to_string());
                    }
                }
            }
            continue;
        }
        lex.scan_fragment(line);
    }
    None
}

fn ensure_real_dir_under(root: &Path, rel_parent: &Path) -> bool {
    match std::fs::symlink_metadata(root) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.is_dir() {
                return false;
            }
        }
        Err(_) => {
            if std::fs::create_dir_all(root).is_err() {
                return false;
            }
        }
    }
    let mut cur = root.to_path_buf();
    for comp in rel_parent.components() {
        let std::path::Component::Normal(seg) = comp else {
            return false;
        };
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) => {
                if m.file_type().is_symlink() || !m.is_dir() {
                    return false;
                }
            }
            Err(_) => {
                if std::fs::create_dir(&cur).is_err() {
                    return false;
                }
            }
        }
    }
    true
}

fn migrate_legacy_sessions_dir(
    base_src: &Path,
    cur_src: &Path,
    dst_root: &Path,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(cur_src) else {
        return;
    };
    for entry in rd.flatten() {
        let entry_path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            migrate_legacy_sessions_dir(base_src, &entry_path, dst_root, depth + 1);
            let _ = std::fs::remove_dir(&entry_path);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let is_jsonl = entry_path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
        if !is_jsonl {
            continue;
        }
        let Ok(rel) = entry_path.strip_prefix(base_src) else {
            continue;
        };
        if rel.as_os_str().is_empty()
            || !rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            continue;
        }
        let dst = dst_root.join(rel);
        if std::fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        let rel_parent = rel.parent().unwrap_or_else(|| Path::new(""));
        if !ensure_real_dir_under(dst_root, rel_parent) {
            continue;
        }
        if std::fs::rename(&entry_path, &dst).is_ok() {
            crate::util::restrict_file(&dst);
        } else if atomic_copy_restricted(&entry_path, &dst).is_ok() {
            let _ = std::fs::remove_file(&entry_path);
        }
    }
}

/// Idempotently normalize legacy `<profile_home>/cli/{auth.json,secrets/traecli_auth.age,sessions/}`
/// into the unified `<profile_home>/{auth.json,secrets/traecli_auth.age,sessions/}` layout with
/// strict symlink and path-traversal guards.
pub(crate) fn normalize_profile_layout(profile_home: &Path) {
    let cli_dir = profile_home.join("cli");
    if !is_real_dir(&cli_dir) {
        return;
    }

    // 1. Migrate non-empty `cli/secrets/traecli_auth.age` -> `secrets/traecli_auth.age` when
    //    root encrypted auth is missing or empty.
    let root_secrets_dir = profile_home.join(SECRETS_DIR);
    let root_age = root_secrets_dir.join(AGE_AUTH_FILE);
    let root_secrets_blocked = std::fs::symlink_metadata(&root_secrets_dir)
        .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir());
    let root_age_blocked = std::fs::symlink_metadata(&root_age)
        .is_ok_and(|m| m.file_type().is_symlink() || m.is_dir());
    if !root_secrets_blocked && !root_age_blocked && !has_nonempty_age_auth(&root_age) {
        if let Some(cli_age) = real_nested_file(&cli_dir, &[SECRETS_DIR, AGE_AUTH_FILE]) {
            if has_nonempty_age_auth(&cli_age)
                && ensure_real_dir_under(profile_home, Path::new(SECRETS_DIR))
            {
                restrict_dir(&root_secrets_dir);
                if atomic_copy_restricted(&cli_age, &root_age).is_ok() {
                    let _ = std::fs::remove_file(&cli_age);
                    let _ = std::fs::remove_dir(cli_dir.join(SECRETS_DIR));
                }
            }
        }
    }

    // 2. Migrate non-empty `cli/auth.json` -> `auth.json` when root plaintext auth is missing or
    //    empty `{}` AND root does not already hold valid encrypted `secrets/traecli_auth.age`
    //    (because `traecli` reads plaintext `auth.json` before `secrets/traecli_auth.age`, so a
    //    stale legacy `cli/auth.json` must never shadow newer encrypted credentials).
    let root_has_encrypted = real_nested_file(profile_home, &[SECRETS_DIR, AGE_AUTH_FILE])
        .is_some_and(|p| has_nonempty_age_auth(&p));
    let root_auth = profile_home.join("auth.json");
    let cli_auth = cli_dir.join("auth.json");
    let root_blocked = std::fs::symlink_metadata(&root_auth)
        .is_ok_and(|m| m.file_type().is_symlink() || m.is_dir());
    if !root_blocked
        && !root_has_encrypted
        && !has_nonempty_auth_json(&root_auth)
        && is_real_file(&cli_auth)
        && has_nonempty_auth_json(&cli_auth)
        && atomic_copy_restricted(&cli_auth, &root_auth).is_ok()
    {
        // Remove legacy copy after atomic install so a future `traecli logout` cannot resurrect it.
        let _ = std::fs::remove_file(&cli_auth);
    }

    // 2b. Whenever root holds active credentials (either `secrets/traecli_auth.age` or `auth.json`),
    //     purge any superseded legacy copies under `cli/` (symlink-guarded via `real_nested_file`)
    //     so they cannot leak stale identity, get exported alongside active credentials, or
    //     resurrect old logins after a future `traecli logout`.
    let root_has_plaintext = real_nested_file(profile_home, &["auth.json"])
        .is_some_and(|p| has_nonempty_auth_json(&p));
    if root_has_encrypted || root_has_plaintext {
        if let Some(stale_cli_auth) = real_nested_file(&cli_dir, &["auth.json"]) {
            let _ = std::fs::remove_file(&stale_cli_auth);
        }
        if let Some(stale_cli_age) = real_nested_file(&cli_dir, &[SECRETS_DIR, AGE_AUTH_FILE]) {
            let _ = std::fs::remove_file(&stale_cli_age);
            let _ = std::fs::remove_dir(cli_dir.join(SECRETS_DIR));
        }
    }

    // 3. Recursively migrate real `.jsonl` files under `cli/sessions/` -> `sessions/`.
    let cli_sessions = cli_dir.join("sessions");
    let dst_sessions = profile_home.join("sessions");
    if !is_real_dir(&cli_sessions) {
        return;
    }
    if std::fs::symlink_metadata(&dst_sessions)
        .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
    {
        return;
    }
    migrate_legacy_sessions_dir(&cli_sessions, &cli_sessions, &dst_sessions, 0);
    let _ = std::fs::remove_dir(&cli_sessions);
}

pub(crate) fn has_isolated_login_credentials(staging_dir: &Path) -> bool {
    real_nested_file(staging_dir, &["auth.json"]).is_some_and(|p| has_nonempty_auth_json(&p))
        || real_nested_file(staging_dir, &["cli", "auth.json"])
            .is_some_and(|p| has_nonempty_auth_json(&p))
        || real_nested_file(staging_dir, &[SECRETS_DIR, AGE_AUTH_FILE])
            .is_some_and(|p| has_nonempty_age_auth(&p))
        || real_nested_file(staging_dir, &["cli", SECRETS_DIR, AGE_AUTH_FILE])
            .is_some_and(|p| has_nonempty_age_auth(&p))
}

pub(crate) fn exportable_profile_files(auth_kind: AccountAuthKind) -> &'static [&'static str] {
    match auth_kind {
        AccountAuthKind::Oauth => &["auth.json", "secrets/traecli_auth.age", "traecli.toml"],
        AccountAuthKind::ApiKey => &["traecli.toml"],
    }
}

pub(crate) fn discover_exportable_profile_files(
    profile_home: &Path,
    auth_kind: AccountAuthKind,
) -> Vec<String> {
    let mut out = Vec::new();
    if auth_kind == AccountAuthKind::Oauth {
        let root_has_plain = real_nested_file(profile_home, &["auth.json"])
            .is_some_and(|p| has_nonempty_auth_json(&p));
        let root_has_age = real_nested_file(profile_home, &[SECRETS_DIR, AGE_AUTH_FILE])
            .is_some_and(|p| has_nonempty_age_auth(&p));
        // Only fall back to legacy `cli/` credentials when root has neither active plaintext nor
        // active encrypted credentials, preventing stale legacy copies from leaking into bundles.
        let cli_has_age = !root_has_age
            && !root_has_plain
            && real_nested_file(profile_home, &["cli", SECRETS_DIR, AGE_AUTH_FILE])
                .is_some_and(|p| has_nonempty_age_auth(&p));
        let cli_has_plain = !root_has_plain
            && !root_has_age
            && !cli_has_age
            && real_nested_file(profile_home, &["cli", "auth.json"])
                .is_some_and(|p| has_nonempty_auth_json(&p));

        if root_has_plain {
            out.push("auth.json".to_string());
        } else if cli_has_plain {
            out.push("cli/auth.json".to_string());
        }
        if root_has_age {
            out.push("secrets/traecli_auth.age".to_string());
        } else if cli_has_age {
            out.push("cli/secrets/traecli_auth.age".to_string());
        }
    }
    if is_real_file(&profile_home.join("traecli.toml")) {
        out.push("traecli.toml".to_string());
    }
    out
}

fn invalid_trae_host_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "account.traeInvalidHost",
        "TRAECLI_HOST must be a valid http:// or https:// URL (for example https://api.example.com)",
    )
    .into()
}

fn is_valid_port(port_str: &str) -> bool {
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

pub(crate) fn validate_trae_host(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid_trae_host_err());
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(invalid_trae_host_err)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.starts_with(':')
        || authority.starts_with('@')
        || authority.ends_with('@')
    {
        return Err(invalid_trae_host_err());
    }
    let hostport = match authority.rsplit_once('@') {
        Some((userinfo, hp)) => {
            if userinfo.is_empty() || hp.is_empty() {
                return Err(invalid_trae_host_err());
            }
            hp
        }
        None => authority,
    };
    if let Some(after_open) = hostport.strip_prefix('[') {
        let Some((addr, after_close)) = after_open.split_once(']') else {
            return Err(invalid_trae_host_err());
        };
        if addr.is_empty() || addr.contains('[') || addr.contains(']') {
            return Err(invalid_trae_host_err());
        }
        if !after_close.is_empty() {
            let Some(port_str) = after_close.strip_prefix(':') else {
                return Err(invalid_trae_host_err());
            };
            if !is_valid_port(port_str) {
                return Err(invalid_trae_host_err());
            }
        }
    } else {
        let (host, port_opt) = match hostport.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        };
        if host.is_empty() || host.contains([':', '[', ']']) {
            return Err(invalid_trae_host_err());
        }
        if let Some(port_str) = port_opt {
            if !is_valid_port(port_str) {
                return Err(invalid_trae_host_err());
            }
        }
    }
    Ok(())
}

pub(crate) fn verify_before_save(
    req: &mut crate::accounts::SaveAccountRequest,
) -> Result<Option<Value>> {
    if req.auth_kind == Some(AccountAuthKind::Oauth) {
        return Ok(None);
    }
    if let Some(cfg) = &req.api_config {
        validate_trae_host(&cfg.base_url)?;
    }
    Ok(None)
}

pub(crate) fn on_profile_saved(acc: &StoredAccount, profile_home: &Path) -> Result<()> {
    std::fs::create_dir_all(profile_home)?;
    ensure_trae_profile_config(profile_home)?;
    normalize_profile_layout(profile_home);
    let secrets_dir = profile_home.join(SECRETS_DIR);
    if is_real_dir(&secrets_dir) {
        restrict_dir(&secrets_dir);
    }
    if acc.auth_kind == AccountAuthKind::ApiKey {
        if let Some(cfg) = &acc.api_config {
            sync_pat_credential_cache(profile_home, cfg, true);
        }
    }
    Ok(())
}

fn expand_host_path(mgr: &AccountManager, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return mgr.home_dir().to_path_buf();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return mgr.home_dir().join(rest);
    }
    crate::paths::expand(trimmed)
}

fn host_trae_home(mgr: &AccountManager) -> PathBuf {
    if let Some(dir) = mgr.host_env("TRAE_HOME").filter(|s| !s.trim().is_empty()) {
        return expand_host_path(mgr, &dir);
    }
    mgr.home_dir().join(".trae")
}

fn host_traecli_home(mgr: &AccountManager) -> PathBuf {
    if let Some(dir) = mgr.host_env("TRAECLI_HOME").filter(|s| !s.trim().is_empty()) {
        return expand_host_path(mgr, &dir);
    }
    host_trae_home(mgr).join("cli")
}

enum HostAuthCandidate {
    Plaintext(PathBuf),
    EncryptedAge(PathBuf),
}

enum HostTraeAuth {
    Plaintext { path: PathBuf, raw: String },
    EncryptedAge { path: PathBuf, sha256: [u8; 32] },
}

fn find_matching_encrypted_account<'a>(
    mgr: &AccountManager,
    accounts: &'a [StoredAccount],
    host_sha256: &[u8; 32],
) -> Option<&'a StoredAccount> {
    accounts.iter().find(|acc| {
        if acc.auth_kind != AccountAuthKind::Oauth {
            return false;
        }
        let home = mgr.profile_home(&acc.agent, &acc.id);
        // If root plaintext `auth.json` is active, it shadows `secrets/traecli_auth.age`.
        if real_nested_file(&home, &["auth.json"]).is_some_and(|p| has_nonempty_auth_json(&p)) {
            return false;
        }
        let age_path = real_nested_file(&home, &[SECRETS_DIR, AGE_AUTH_FILE])
            .or_else(|| real_nested_file(&home, &["cli", SECRETS_DIR, AGE_AUTH_FILE]));
        age_path
            .and_then(|p| read_nonempty_age_auth_bytes(&p))
            .is_some_and(|raw| sha256_bytes(&raw) == *host_sha256)
    })
}

/// Resolve host credential search candidates matching `traecli`'s real precedence:
/// - When `TRAECLI_HOME` is explicitly set, check ONLY `$TRAECLI_HOME/auth.json` then
///   `$TRAECLI_HOME/secrets/traecli_auth.age` (never fall back to `~/.trae/...`, matching
///   `traecli` reporting not logged in).
/// - Otherwise check `$TRAE_HOME/cli/{auth.json,secrets/traecli_auth.age}` first and fall back
///   to legacy `$TRAE_HOME/{auth.json,secrets/traecli_auth.age}`.
fn host_trae_auth_candidates(mgr: &AccountManager) -> Vec<HostAuthCandidate> {
    if let Some(dir) = mgr.host_env("TRAECLI_HOME").filter(|s| !s.trim().is_empty()) {
        let base = expand_host_path(mgr, &dir);
        return vec![
            HostAuthCandidate::Plaintext(base.join("auth.json")),
            HostAuthCandidate::EncryptedAge(base.join(SECRETS_DIR).join(AGE_AUTH_FILE)),
        ];
    }
    let root = host_trae_home(mgr);
    let cli = root.join("cli");
    vec![
        HostAuthCandidate::Plaintext(cli.join("auth.json")),
        HostAuthCandidate::EncryptedAge(cli.join(SECRETS_DIR).join(AGE_AUTH_FILE)),
        HostAuthCandidate::Plaintext(root.join("auth.json")),
        HostAuthCandidate::EncryptedAge(root.join(SECRETS_DIR).join(AGE_AUTH_FILE)),
    ]
}

fn find_host_trae_auth(mgr: &AccountManager) -> Option<HostTraeAuth> {
    for cand in host_trae_auth_candidates(mgr) {
        match cand {
            HostAuthCandidate::Plaintext(path) => {
                if let Some(raw) = read_nonempty_auth_json(&path) {
                    return Some(HostTraeAuth::Plaintext { path, raw });
                }
            }
            HostAuthCandidate::EncryptedAge(path) => {
                if let Some(raw) = read_nonempty_age_auth_bytes(&path) {
                    let sha256 = sha256_bytes(&raw);
                    return Some(HostTraeAuth::EncryptedAge { path, sha256 });
                }
            }
        }
    }
    None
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
            let mut homes = Vec::new();
            let mut push_unique = |p: PathBuf| {
                if !homes.contains(&p) {
                    homes.push(p);
                }
            };
            match from_id {
                Some(fid) => push_unique(mgr.profile_home(&agent, fid)),
                None => {
                    push_unique(host_traecli_home(mgr));
                    push_unique(host_trae_home(mgr));
                    push_unique(mgr.home_dir().join(".trae").join("cli"));
                    push_unique(mgr.home_dir().join(".trae"));
                }
            }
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
    let host_home = host_trae_home(mgr);
    let want_api_key = source == Some("apiKey");
    let want_oauth = source == Some("oauth");

    let env_pat = mgr
        .host_env("TRAECLI_PERSONAL_ACCESS_TOKEN")
        .filter(|s| !s.trim().is_empty());

    let capture_pat = |pat: String| -> Result<CapturedAccount> {
        let cfg_src = host_home.join("traecli.toml");
        let base_url = mgr
            .host_env("TRAECLI_HOST")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| read_traecli_toml_base_url(&cfg_src))
            .unwrap_or_default();
        let dst = mgr.profile_home(agent, new_id);
        std::fs::create_dir_all(&dst)?;
        if is_real_file(&cfg_src) {
            let _ = atomic_copy_restricted(&cfg_src, &dst.join("traecli.toml"));
        }
        ensure_trae_profile_config(&dst)?;
        let api_cfg = yi_proto::ApiKeyConfig {
            api_key: pat,
            base_url: base_url.clone(),
            ..Default::default()
        };
        sync_pat_credential_cache(&dst, &api_cfg, false);
        Ok(CapturedAccount {
            auth_kind: AccountAuthKind::ApiKey,
            identity: AccountIdentity {
                plan: Some("enterprise-pat".into()),
                workspace: (!base_url.is_empty()).then_some(base_url),
                ..Default::default()
            },
            api_config: Some(api_cfg),
            snapshot: None,
            set_active: false,
        })
    };

    if want_api_key {
        if let Some(pat) = env_pat {
            return capture_pat(pat);
        }
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.traeNotLoggedIn",
            "TRAECLI_PERSONAL_ACCESS_TOKEN is not set on this machine.",
        ));
    }
    if !want_oauth {
        if let Some(pat) = env_pat {
            return capture_pat(pat);
        }
    }

    match find_host_trae_auth(mgr) {
        Some(HostTraeAuth::Plaintext { path: auth_src, .. }) => {
            let dst = mgr.profile_home(agent, new_id);
            std::fs::create_dir_all(&dst)?;
            atomic_copy_restricted(&auth_src, &dst.join("auth.json"))?;
            let cfg_src = host_home.join("traecli.toml");
            if is_real_file(&cfg_src) {
                let _ = atomic_copy_restricted(&cfg_src, &dst.join("traecli.toml"));
            }
            ensure_trae_profile_config(&dst)?;
            let identity = parse_profile_dir_identity(&dst);
            return Ok(CapturedAccount {
                auth_kind: AccountAuthKind::Oauth,
                identity,
                api_config: None,
                snapshot: None,
                set_active: false,
            });
        }
        Some(HostTraeAuth::EncryptedAge { path: age_src, .. }) => {
            let dst = mgr.profile_home(agent, new_id);
            let secrets_dir = dst.join(SECRETS_DIR);
            std::fs::create_dir_all(&secrets_dir)?;
            restrict_dir(&secrets_dir);
            atomic_copy_restricted(&age_src, &secrets_dir.join(AGE_AUTH_FILE))?;
            let cfg_src = host_home.join("traecli.toml");
            if is_real_file(&cfg_src) {
                let _ = atomic_copy_restricted(&cfg_src, &dst.join("traecli.toml"));
            }
            ensure_trae_profile_config(&dst)?;
            return Ok(CapturedAccount {
                auth_kind: AccountAuthKind::Oauth,
                identity: AccountIdentity::default(),
                api_config: None,
                snapshot: None,
                set_active: false,
            });
        }
        None => {}
    }

    bail!(AppError::coded(
        error_codes::NOT_FOUND,
        "account.traeNotLoggedIn",
        "No TRAE credentials found in ~/.trae/cli/secrets/traecli_auth.age, ~/.trae/cli/auth.json (~/.trae/auth.json), or TRAECLI_PERSONAL_ACCESS_TOKEN. Run `traecli login` first.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::sync::Arc;
    use yi_proto::ApiKeyConfig;

    fn test_mgr(tmp: &tempfile::TempDir) -> AccountManager {
        AccountManager::with_dirs(
            Arc::new(crate::agents::AgentRegistry::new(false)),
            tmp.path().join("base"),
            tmp.path().join("home"),
        )
    }

    fn make_stored_account(
        id: &str,
        auth_kind: AccountAuthKind,
        api_config: Option<ApiKeyConfig>,
    ) -> StoredAccount {
        StoredAccount {
            id: id.into(),
            agent: AgentId::builtin(super::super::ID),
            label: format!("Account {id}"),
            auth_kind,
            allow_auto_failover: auth_kind == AccountAuthKind::Oauth,
            priority: 0,
            identity: AccountIdentity::default(),
            api_config,
            updated_at: 0,
        }
    }

    #[test]
    fn login_staging_and_command_set_unified_homes_and_full_unset() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        prepare_login_staging(&staging).unwrap();
        let toml = std::fs::read_to_string(staging.join("traecli.toml")).unwrap();
        assert_eq!(toml.trim(), r#"cli_auth_credentials_store = "file""#);

        let cmd = login_command("personal", Some(&staging));
        assert_eq!(cmd.args, vec!["login", "--personal"]);
        let expected_dir = staging.display().to_string();
        assert!(cmd
            .env_set
            .iter()
            .any(|(k, v)| k == "TRAE_HOME" && v == &expected_dir));
        assert!(cmd
            .env_set
            .iter()
            .any(|(k, v)| k == "TRAECLI_HOME" && v == &expected_dir));
        for var in ISOLATED_ENV_UNSET {
            assert!(
                cmd.env_unset.iter().any(|u| u == var),
                "missing unset var {var}"
            );
        }
        assert_eq!(cmd.env_unset.len(), 13);

        // Missing or empty `{}` auth.json must be rejected.
        assert!(!has_isolated_login_credentials(&staging));
        std::fs::write(staging.join("auth.json"), "{}\n").unwrap();
        assert!(!has_isolated_login_credentials(&staging));

        // Legacy `cli/auth.json` is accepted, as is unified `auth.json`.
        std::fs::create_dir_all(staging.join("cli")).unwrap();
        std::fs::write(
            staging.join("cli").join("auth.json"),
            r#"{"trae":{"user_email":"u@example.com","login_method":"trae_tob_browser"}}"#,
        )
        .unwrap();
        assert!(has_isolated_login_credentials(&staging));
        let relogin = login_command("relogin", Some(&staging));
        assert_eq!(relogin.args, vec!["login", "--enterprise"]);

        std::fs::write(
            staging.join("auth.json"),
            r#"{"trae":{"user_email":"p@example.com","login_method":"trae_personal_browser"}}"#,
        )
        .unwrap();
        assert!(has_isolated_login_credentials(&staging));
        let relogin_personal = login_command("relogin", Some(&staging));
        assert_eq!(relogin_personal.args, vec!["login", "--personal"]);
    }

    #[test]
    fn normalize_profile_layout_migrates_auth_and_sessions_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("profile");
        let cli_auth = home.join("cli").join("auth.json");
        let cli_s1 = home
            .join("cli")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-s1.jsonl");
        let cli_s2 = home
            .join("cli")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-s2.jsonl");
        let dst_s2 = home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-s2.jsonl");
        let cli_extra = home.join("cli").join("sessions").join("keep.txt");

        std::fs::create_dir_all(cli_s1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dst_s2.parent().unwrap()).unwrap();
        // Root auth is empty `{}` -> must be replaced by non-empty cli/auth.json.
        std::fs::write(home.join("auth.json"), "{}\n").unwrap();
        std::fs::write(
            &cli_auth,
            r#"{"trae":{"user_email":"migrated@example.com","login_method":"trae_personal_browser"}}"#,
        )
        .unwrap();
        std::fs::write(&cli_s1, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\"}}\n").unwrap();
        std::fs::write(&cli_s2, "{\"old\":true}\n").unwrap();
        std::fs::write(&dst_s2, "{\"newer\":true}\n").unwrap();
        std::fs::write(&cli_extra, "non-jsonl").unwrap();

        #[cfg(unix)]
        let symlink_secret = {
            let secret = tmp.path().join("outside.jsonl");
            std::fs::write(&secret, "{\"secret\":true}\n").unwrap();
            std::os::unix::fs::symlink(
                &secret,
                home.join("cli").join("sessions").join("evil.jsonl"),
            )
            .unwrap();
            let outside_dir = tmp.path().join("outside-dir");
            std::fs::create_dir_all(&outside_dir).unwrap();
            std::fs::write(outside_dir.join("leak.jsonl"), "{}\n").unwrap();
            std::os::unix::fs::symlink(
                &outside_dir,
                home.join("cli").join("sessions").join("evil-dir"),
            )
            .unwrap();
            secret
        };

        normalize_profile_layout(&home);

        // Auth migrated and legacy copy removed.
        let migrated_auth = std::fs::read_to_string(home.join("auth.json")).unwrap();
        assert!(migrated_auth.contains("migrated@example.com"));
        assert!(!cli_auth.exists());

        // s1 migrated and removed from cli/sessions.
        let dst_s1 = home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-s1.jsonl");
        assert!(dst_s1.is_file());
        assert!(!cli_s1.exists());

        // Existing newer s2 was NOT overwritten.
        assert_eq!(std::fs::read_to_string(&dst_s2).unwrap(), "{\"newer\":true}\n");
        // Non-jsonl file left untouched.
        assert!(cli_extra.is_file());

        #[cfg(unix)]
        {
            assert!(!home.join("sessions").join("evil.jsonl").exists());
            assert!(!home.join("sessions").join("evil-dir").exists());
            assert!(symlink_secret.is_file());
        }

        // Second call is a safe idempotent no-op.
        normalize_profile_layout(&home);
        assert_eq!(std::fs::read_to_string(&dst_s2).unwrap(), "{\"newer\":true}\n");
    }

    #[test]
    fn ensure_trae_profile_config_handles_bom_quoted_dups_multiline_and_idempotency() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("cfg");
        std::fs::create_dir_all(&home).unwrap();
        let toml_path = home.join("traecli.toml");

        // 1. Missing file creates default file store setting.
        ensure_trae_profile_config(&home).unwrap();
        assert_eq!(
            std::fs::read_to_string(&toml_path).unwrap(),
            "cli_auth_credentials_store = \"file\"\n"
        );

        // 2. Complex file with BOM, multiline array & strings containing `[not a table]`,
        //    quoted & duplicate `cli_auth_credentials_store`, legacy top-level `base_url`,
        //    and a `[model_providers.custom]` table whose `base_url` must be preserved.
        let complex = concat!(
            "\u{feff}# header\n",
            "arr = [\n",
            "  \"[not a table]\",\n",
            "  \"ok\"\n",
            "]\n",
            "note = \"\"\"\n",
            "[also not a table]\n",
            "base_url = \"inside multiline string\"\n",
            "\"\"\"\n",
            "lit = '''\n",
            "[still not a table]\n",
            "'''\n",
            "\"cli_auth_credentials_store\" = \"keyring\"\n",
            "'cli_auth_credentials_store' = \"auto\"\n",
            "cli_auth_credentials_store = \"file\"\n",
            "base_url = \"https://legacy-top.example\"\n",
            "\n",
            "[model_providers.custom]\n",
            "base_url = \"https://keep-section.example\"\n",
        );
        std::fs::write(&toml_path, complex).unwrap();
        ensure_trae_profile_config(&home).unwrap();
        let out = std::fs::read_to_string(&toml_path).unwrap();
        assert!(!out.starts_with('\u{feff}'));
        assert_eq!(
            out.matches("cli_auth_credentials_store").count(),
            1,
            "expected deduplicated top-level key:\n{out}"
        );
        assert!(out.contains("cli_auth_credentials_store = \"file\"\n"));
        assert!(!out.contains("https://legacy-top.example"));
        assert!(out.contains("base_url = \"https://keep-section.example\""));
        assert!(out.contains("base_url = \"inside multiline string\""));
        assert!(
            out.find("cli_auth_credentials_store = \"file\"").unwrap()
                < out.find("[model_providers.custom]").unwrap()
        );

        // 3. Idempotent when already normalized (preserves trailing comment and CRLF).
        let already_ok = "model = \"doubao\"\r\ncli_auth_credentials_store = \"file\" # keep\r\n\r\n[section]\r\nbase_url = \"https://s.example\"\r\n";
        std::fs::write(&toml_path, already_ok).unwrap();
        ensure_trae_profile_config(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&toml_path).unwrap(), already_ok);

        // 4. Inserts before first section when absent at top level.
        let section_only = "[model_providers.custom]\nbase_url = \"https://s.example\"\n";
        std::fs::write(&toml_path, section_only).unwrap();
        ensure_trae_profile_config(&home).unwrap();
        let after = std::fs::read_to_string(&toml_path).unwrap();
        assert!(
            after.starts_with("cli_auth_credentials_store = \"file\"\n[model_providers.custom]\n"),
            "unexpected output:\n{after}"
        );
    }

    #[test]
    fn validate_trae_host_and_verify_before_save_cover_create_and_edit() {
        for ok in [
            "",
            "   ",
            "https://api.example.com",
            "https://api.example.com/",
            "https://api.example.com:8443/custom/v1",
            "http://127.0.0.1:8080",
            "http://[::1]:8080/v1",
            "https://[2001:db8::1]",
        ] {
            assert!(validate_trae_host(ok).is_ok(), "expected ok for {ok:?}");
        }

        for bad in [
            "api.example.com",
            "127.0.0.1:8080",
            "ftp://api.example.com",
            "https://",
            "https:///path",
            "https://:8080",
            "https://api.example.com:0",
            "https://api.example.com:+80",
            "https://api.example.com:99999",
            "https://api.example.com:abc",
            "https://bad host.example",
            "https://bad\ninject",
            "https://[]",
            "https://[::1]oops",
            "http://[::1]:+8080",
        ] {
            let err = validate_trae_host(bad).unwrap_err();
            let app = err.downcast_ref::<AppError>().expect("AppError");
            assert_eq!(app.code, error_codes::INVALID_PARAMS, "bad={bad:?}");
            assert_eq!(
                app.detail.as_ref().map(|d| d.key.as_str()),
                Some("account.traeInvalidHost"),
                "bad={bad:?}"
            );
        }

        // Create path (id = None) rejects invalid URL.
        let mut create_req = crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin(super::super::ID));
        create_req.auth_kind = Some(AccountAuthKind::ApiKey);
        create_req.api_config = Some(ApiKeyConfig {
            api_key: "trae_pat_123".into(),
            base_url: "api.internal:8443".into(),
            ..Default::default()
        });
        assert!(verify_before_save(&mut create_req).is_err());

        // Edit path (id = Some(...), auth_kind = None) also rejects invalid URL.
        let mut edit_req = crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin(super::super::ID));
        edit_req.id = Some("acc-1".into());
        edit_req.api_config = Some(ApiKeyConfig {
            api_key: "trae_pat_123".into(),
            base_url: "missing-scheme.example".into(),
            ..Default::default()
        });
        assert!(verify_before_save(&mut edit_req).is_err());

        // Valid URL passes both create and edit.
        edit_req.api_config.as_mut().unwrap().base_url = "https://api.trae.example/v1".into();
        assert!(verify_before_save(&mut edit_req).is_ok());

        // OAuth bypasses PAT base_url check.
        let mut oauth_req = crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin(super::super::ID));
        oauth_req.auth_kind = Some(AccountAuthKind::Oauth);
        assert!(verify_before_save(&mut oauth_req).is_ok());
    }

    #[test]
    fn capture_host_pat_uses_host_trae_home_prefers_traecli_host_and_ignores_login_base_url() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_mgr(&tmp);
        let agent = AgentId::builtin(super::super::ID);

        // Custom TRAE_HOME with `~` anchored to `mgr.home_dir()`.
        let custom_home = mgr.home_dir().join("my-trae");
        std::fs::create_dir_all(&custom_home).unwrap();
        std::fs::write(
            custom_home.join("traecli.toml"),
            "trae_login_base_url = \"https://login-only.invalid\"\n",
        )
        .unwrap();
        mgr.set_test_env(&[
            ("TRAE_HOME", "~/my-trae"),
            ("TRAECLI_PERSONAL_ACCESS_TOKEN", "pat_secret_1"),
        ]);

        // Must NOT fall back to `trae_login_base_url`.
        let cap1 = capture_host(&mgr, &agent, "pat-1", Some("apiKey")).unwrap();
        assert_eq!(cap1.auth_kind, AccountAuthKind::ApiKey);
        assert_eq!(cap1.api_config.as_ref().unwrap().base_url, "");
        let dst1_toml =
            std::fs::read_to_string(mgr.profile_home(&agent, "pat-1").join("traecli.toml"))
                .unwrap();
        assert!(dst1_toml.contains(r#"cli_auth_credentials_store = "file""#));

        // Legacy top-level `base_url` is read when `TRAECLI_HOST` is unset, and stripped in target.
        std::fs::write(
            custom_home.join("traecli.toml"),
            "base_url = \"https://legacy.example\"\n[section]\nbase_url = \"https://keep.example\"\n",
        )
        .unwrap();
        let cap2 = capture_host(&mgr, &agent, "pat-2", Some("apiKey")).unwrap();
        assert_eq!(
            cap2.api_config.as_ref().unwrap().base_url,
            "https://legacy.example"
        );
        let dst2_toml =
            std::fs::read_to_string(mgr.profile_home(&agent, "pat-2").join("traecli.toml"))
                .unwrap();
        assert!(dst2_toml.contains(r#"cli_auth_credentials_store = "file""#));
        assert!(!dst2_toml.contains("https://legacy.example"));
        assert!(dst2_toml.contains("https://keep.example"));

        // Explicit `TRAECLI_HOST` takes priority over legacy top-level `base_url`.
        mgr.set_test_env(&[
            ("TRAE_HOME", "~/my-trae"),
            ("TRAECLI_PERSONAL_ACCESS_TOKEN", "pat_secret_1"),
            ("TRAECLI_HOST", "https://host-override.example/v1"),
        ]);
        let cap3 = capture_host(&mgr, &agent, "pat-3", Some("apiKey")).unwrap();
        assert_eq!(
            cap3.api_config.as_ref().unwrap().base_url,
            "https://host-override.example/v1"
        );
    }

    #[test]
    fn pat_credential_cache_invalidates_only_when_pat_or_host_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_mgr(&tmp);
        let agent = AgentId::builtin(super::super::ID);

        // 1. Legacy PAT profile with existing auth.json and NO `.yi-pat-fingerprint`:
        //    first `resolve_launch` records baseline WITHOUT deleting existing `auth.json`.
        let mut acc = make_stored_account(
            "pat-legacy",
            AccountAuthKind::ApiKey,
            Some(ApiKeyConfig {
                api_key: "pat_token_v1".into(),
                base_url: "https://host-v1.example".into(),
                ..Default::default()
            }),
        );
        let home = mgr.profile_home(&agent, &acc.id);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("auth.json"), r#"{"trae":{"user_id":"cached"}}"#).unwrap();

        let _ = resolve_launch(&mgr, &acc);
        assert!(home.join("auth.json").is_file());
        let fp1 = std::fs::read_to_string(home.join(PAT_FINGERPRINT_FILE)).unwrap();
        assert!(!fp1.contains("pat_token_v1"));
        assert!(!fp1.contains("host-v1.example"));

        // 2. Editing only label / allow_auto_failover keeps `auth.json`.
        acc.label = "Renamed PAT".into();
        acc.allow_auto_failover = true;
        on_profile_saved(&acc, &home).unwrap();
        assert!(home.join("auth.json").is_file());

        // 3. Changing `api_key` clears `auth.json` and `cli/auth.json` and updates fingerprint.
        std::fs::create_dir_all(home.join("cli")).unwrap();
        std::fs::write(
            home.join("cli").join("auth.json"),
            r#"{"trae":{"user_id":"stale-cli"}}"#,
        )
        .unwrap();
        acc.api_config.as_mut().unwrap().api_key = "pat_token_v2".into();
        on_profile_saved(&acc, &home).unwrap();
        assert!(!home.join("auth.json").exists());
        assert!(!home.join("cli").join("auth.json").exists());
        let fp2 = std::fs::read_to_string(home.join(PAT_FINGERPRINT_FILE)).unwrap();
        assert_ne!(fp1, fp2);
        assert!(!fp2.contains("pat_token_v2"));

        // 4. Changing `base_url` also clears `auth.json`.
        std::fs::write(home.join("auth.json"), r#"{"trae":{"user_id":"cached2"}}"#).unwrap();
        acc.api_config.as_mut().unwrap().base_url = "https://host-v2.example".into();
        on_profile_saved(&acc, &home).unwrap();
        assert!(!home.join("auth.json").exists());

        // 5. Symlinked `cli` directory must never allow deleting an outside `auth.json`.
        #[cfg(unix)]
        {
            let _ = std::fs::remove_dir_all(home.join("cli"));
            let outside_cli = tmp.path().join("outside-cli");
            std::fs::create_dir_all(&outside_cli).unwrap();
            let outside_auth = outside_cli.join("auth.json");
            std::fs::write(&outside_auth, r#"{"trae":{"user_id":"outside"}}"#).unwrap();
            std::os::unix::fs::symlink(&outside_cli, home.join("cli")).unwrap();
            std::fs::write(home.join("auth.json"), r#"{"trae":{"user_id":"cached3"}}"#).unwrap();

            acc.api_config.as_mut().unwrap().api_key = "pat_token_v3".into();
            on_profile_saved(&acc, &home).unwrap();
            assert!(!home.join("auth.json").exists());
            assert!(
                outside_auth.is_file(),
                "outside auth.json behind symlinked cli dir must not be removed"
            );
        }
    }

    #[test]
    fn resolve_launch_unsets_all_13_vars_retains_pat_vars_and_scrubs_secrets_selectively() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_mgr(&tmp);

        let oauth_acc = make_stored_account("oauth-1", AccountAuthKind::Oauth, None);
        let oauth_spec = resolve_launch(&mgr, &oauth_acc);
        assert_eq!(oauth_spec.env.get("TRAE_HOME"), oauth_spec.env.get("TRAECLI_HOME"));
        assert_eq!(oauth_spec.env_unset.len(), 13);
        for var in ISOLATED_ENV_UNSET {
            assert!(oauth_spec.env_unset.iter().any(|u| u == var));
        }

        let mut extra_env = BTreeMap::new();
        extra_env.insert("CUSTOM_SECRET".into(), "super_secret_9876".into());
        extra_env.insert("TRAE_API_BASE_URL".into(), "https://override.example".into());
        let pat_acc = make_stored_account(
            "pat-1",
            AccountAuthKind::ApiKey,
            Some(ApiKeyConfig {
                api_key: "trae_pat_secret_12345".into(),
                base_url: "https://corp.trae.example/v1".into(),
                extra_env,
                ..Default::default()
            }),
        );
        let pat_spec = resolve_launch(&mgr, &pat_acc);
        assert_eq!(pat_spec.env.get("TRAE_HOME"), pat_spec.env.get("TRAECLI_HOME"));
        assert_eq!(
            pat_spec.env.get("TRAECLI_PERSONAL_ACCESS_TOKEN").map(String::as_str),
            Some("trae_pat_secret_12345")
        );
        assert_eq!(
            pat_spec.env.get("TRAECLI_HOST").map(String::as_str),
            Some("https://corp.trae.example/v1")
        );
        assert_eq!(pat_spec.auth_method.as_deref(), Some("trae-tob-pat"));
        assert_eq!(
            pat_spec.extra_fingerprint.as_deref(),
            Some("https://corp.trae.example/v1")
        );
        assert!(!pat_spec.env_unset.iter().any(|u| u == "TRAECLI_PERSONAL_ACCESS_TOKEN"));
        assert!(!pat_spec.env_unset.iter().any(|u| u == "TRAECLI_HOST"));
        assert!(!pat_spec.env_unset.iter().any(|u| u == "TRAE_API_BASE_URL"));
        assert!(pat_spec.env_unset.iter().any(|u| u == "TRAE_ACCESS_TOKEN"));
        assert!(pat_spec.env_unset.iter().any(|u| u == "TRAE_SQLITE_HOME"));

        // Selective secret scrubbing redacts sensitive keys while keeping paths/host readable.
        let mut env = pat_spec.env.clone();
        env.insert("TRAECLI_BYTECLOUD_JWT".into(), "eyJ.secret.jwt".into());
        let diag = format!(
            "home={} cli={} host={} pat=trae_pat_secret_12345 jwt=eyJ.secret.jwt custom=super_secret_9876",
            env["TRAE_HOME"], env["TRAECLI_HOME"], env["TRAECLI_HOST"]
        );
        let clean = scrub_trae_secrets(&diag, &env);
        assert!(clean.contains(&env["TRAE_HOME"]));
        assert!(clean.contains(&env["TRAECLI_HOME"]));
        assert!(clean.contains("https://corp.trae.example/v1"));
        assert!(!clean.contains("trae_pat_secret_12345"));
        assert!(!clean.contains("eyJ.secret.jwt"));
        assert!(!clean.contains("super_secret_9876"));
    }

    #[test]
    fn host_detection_capture_and_history_copy_follow_traecli_home_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_mgr(&tmp);
        let agent = AgentId::builtin(super::super::ID);

        // Legacy `~/.trae/auth.json` exists on host.
        let legacy_dir = mgr.home_dir().join(".trae");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("auth.json"),
            r#"{"trae":{"user_email":"legacy@example.com","login_method":"trae_personal_browser"}}"#,
        )
        .unwrap();

        // 1. Explicit `TRAECLI_HOME` with no `auth.json` must NOT fall back to `~/.trae/auth.json`.
        let empty_cli_home = mgr.home_dir().join("isolated-cli-home");
        std::fs::create_dir_all(&empty_cli_home).unwrap();
        mgr.set_test_env(&[("TRAECLI_HOME", "~/isolated-cli-home")]);
        let st_missing = probe_native_status(&mgr, &[]);
        assert!(!st_missing.logged_in);
        assert!(!st_missing.has_local_oauth);
        assert!(capture_host(&mgr, &agent, "c1", None).is_err());

        // 2. Unset `TRAECLI_HOME`: prefers `~/.trae/cli/auth.json` over legacy `~/.trae/auth.json`.
        mgr.set_test_env(&[]);
        let cli_dir = legacy_dir.join("cli");
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::write(
            cli_dir.join("auth.json"),
            r#"{"trae":{"user_email":"modern@example.com","user_id":"u_mod","login_method":"trae_personal_browser"}}"#,
        )
        .unwrap();
        let st_cli = probe_native_status(&mgr, &[]);
        assert!(st_cli.logged_in);
        assert_eq!(st_cli.auth_method.as_deref(), Some("oauth"));
        assert_eq!(st_cli.email.as_deref(), Some("modern@example.com"));
        assert_eq!(st_cli.plan.as_deref(), Some("personal"));
        assert!(st_cli.has_local_oauth);

        // 3. R2 Note 1: when BOTH `TRAECLI_PERSONAL_ACCESS_TOKEN` and local OAuth exist,
        //    `probe_native_status` reports `env_api_key` AND `has_local_oauth: true`.
        mgr.set_test_env(&[("TRAECLI_PERSONAL_ACCESS_TOKEN", "host_pat_999")]);
        let st_both = probe_native_status(&mgr, &[]);
        assert!(st_both.logged_in);
        assert_eq!(st_both.auth_method.as_deref(), Some("env_api_key"));
        assert!(st_both.has_local_oauth);

        // Capturing explicit oauth grabs `~/.trae/cli/auth.json` and writes `traecli.toml`.
        let cap_oauth = capture_host(&mgr, &agent, "c-oauth", Some("oauth")).unwrap();
        assert_eq!(cap_oauth.auth_kind, AccountAuthKind::Oauth);
        assert_eq!(cap_oauth.identity.email.as_deref(), Some("modern@example.com"));
        assert!(mgr.profile_home(&agent, "c-oauth").join("auth.json").is_file());
        let cap_toml =
            std::fs::read_to_string(mgr.profile_home(&agent, "c-oauth").join("traecli.toml"))
                .unwrap();
        assert!(cap_toml.contains(r#"cli_auth_credentials_store = "file""#));

        // 4. `copy_session_history` copies from `~/.trae/cli/sessions/` with order-preserving dedup.
        mgr.set_test_env(&[]);
        let sess_src = cli_dir
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-ext-host-1.jsonl");
        std::fs::create_dir_all(sess_src.parent().unwrap()).unwrap();
        std::fs::write(&sess_src, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"ext-host-1\"}}\n").unwrap();
        let dst_acc = make_stored_account("dst-acc", AccountAuthKind::Oauth, None);
        assert!(copy_session_history(&mgr, None, None, &dst_acc, "ext-host-1").unwrap());
        let copied_dst = mgr
            .profile_home(&agent, &dst_acc.id)
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-ext-host-1.jsonl");
        assert!(copied_dst.is_file());
    }

    #[test]
    fn parses_trae_auth_json_identity_all_methods_and_blocks_raw_secrets() {
        let raw = r#"{"email":"","userId":"u_42","displayName":"Alice","accountKind":"personal"}"#;
        let id = parse_auth_json_identity(raw);
        assert_eq!(id.account_key.as_deref(), Some("u_42"));
        assert_eq!(id.email.as_deref(), Some("Alice"));
        assert_eq!(id.plan.as_deref(), Some("personal"));

        // Real `TraeAuthData` login_method mappings.
        for (method, expected) in [
            ("trae_personal_browser", "personal"),
            ("trae_tob_password", "enterprise"),
            ("trae_tob_issued_token", "enterprise"),
            ("trae_tob_browser", "enterprise"),
            ("trae_tob_pat", "enterprise"),
            ("trae_browser", "employee"),
            ("byte_dance_sso_browser", "employee"),
            ("bytedance_sso_device", "employee"),
            ("byte_cloud_service_account", "employee"),
            ("git_codebase", "employee"),
        ] {
            let doc = serde_json::json!({
                "trae": {
                    "user_email": "dev@example.com",
                    "user_id": "u_99",
                    "login_method": method
                }
            })
            .to_string();
            let parsed = parse_auth_json_identity(&doc);
            assert_eq!(parsed.email.as_deref(), Some("dev@example.com"));
            assert_eq!(parsed.account_key.as_deref(), Some("u_99"));
            assert_eq!(
                parsed.plan.as_deref(),
                Some(expected),
                "method={method}"
            );
        }

        // Enterprise detection for relogin covers `trae_tob_browser` and `trae_tob_pat`.
        let tmp = tempfile::tempdir().unwrap();
        for method in ["trae_tob_browser", "trae_tob_pat"] {
            std::fs::write(
                tmp.path().join("auth.json"),
                serde_json::json!({"trae": {"login_method": method}}).to_string(),
            )
            .unwrap();
            assert!(is_enterprise_profile(tmp.path()), "method={method}");
        }

        // Raw non-JWT tokens / private keys must NEVER enter AccountIdentity.
        let secret_only = r#"{
            "access_token": "opaque_secret_token",
            "refresh_token": "opaque_refresh_secret",
            "private_key_pkcs8": "-----BEGIN PRIVATE KEY-----",
            "trae": {
                "access_token": "opaque_trae_token",
                "refresh_token": "opaque_trae_refresh"
            }
        }"#;
        let parsed_secret = parse_auth_json_identity(secret_only);
        assert_eq!(parsed_secret.account_key, None);
        assert_eq!(parsed_secret.email, None);

        // `account_fingerprint` is only a fallback when user_id / account_id / JWT sub are absent.
        let fp_only = r#"{"trae":{"account_fingerprint":"fp_abc123"}}"#;
        assert_eq!(
            parse_auth_json_identity(fp_only).account_key.as_deref(),
            Some("fp_abc123")
        );

        // `parse_host_identity` skips empty `{}` in `.trae/cli/auth.json` and falls back to `.trae/auth.json`.
        let mut snap = SnapshotBundle::default();
        snap.files.insert(
            ".trae/cli/auth.json".into(),
            base64::engine::general_purpose::STANDARD.encode(b"{}"),
        );
        snap.files.insert(
            ".trae/auth.json".into(),
            base64::engine::general_purpose::STANDARD
                .encode(br#"{"trae":{"user_email":"fallback@example.com","login_method":"trae_personal_browser"}}"#),
        );
        let host_id = parse_host_identity(&snap);
        assert_eq!(host_id.email.as_deref(), Some("fallback@example.com"));
        assert_eq!(host_id.plan.as_deref(), Some("personal"));
    }

    fn fake_age_file(payload_len: usize) -> Vec<u8> {
        let mut out = b"age-encryption.org/v1\n-> scrypt oV9NiMhocIFrb+F0UuSlzQ 18\nyFgNXdFakeRecipientBodyBytes123456789012345\n--- FakeHeaderMacBase64Value1234567890123456789\n".to_vec();
        out.extend(std::iter::repeat_n(0xabu8, payload_len));
        out
    }

    #[test]
    fn encrypted_age_auth_detection_validation_and_relogin_plan_fallback() {
        // Reject corrupt, header-only, logged-out empty SecretsFile (58-byte payload),
        // and empty CODEX_AUTH="{}" (75-byte payload).
        assert!(!is_nonempty_age_auth_bytes(b""));
        assert!(!is_nonempty_age_auth_bytes(b"not-valid-age"));
        assert!(!is_nonempty_age_auth_bytes(b"age-encryption.org/v1\n-> scrypt abc 18\n"));
        assert!(!is_nonempty_age_auth_bytes(&fake_age_file(0)));
        assert!(!is_nonempty_age_auth_bytes(&fake_age_file(58)));
        assert!(!is_nonempty_age_auth_bytes(&fake_age_file(75)));
        // Accept real encrypted credentials (minimal API key = 148, personal OAuth = ~1275).
        assert!(is_nonempty_age_auth_bytes(&fake_age_file(148)));
        assert!(is_nonempty_age_auth_bytes(&fake_age_file(1275)));

        let tmp = tempfile::tempdir().unwrap();
        let acc_dir = tmp.path().join("acc_1");
        let staging = acc_dir.join("home");
        prepare_login_staging(&staging).unwrap();

        // Logged-out empty age file must NOT pass `has_isolated_login_credentials`.
        std::fs::create_dir_all(staging.join("secrets")).unwrap();
        std::fs::write(
            staging.join("secrets").join("traecli_auth.age"),
            fake_age_file(58),
        )
        .unwrap();
        assert!(!has_isolated_login_credentials(&staging));

        // Populated encrypted age file passes `has_isolated_login_credentials`.
        std::fs::write(
            staging.join("secrets").join("traecli_auth.age"),
            fake_age_file(1275),
        )
        .unwrap();
        assert!(has_isolated_login_credentials(&staging));

        // Relogin picks `--enterprise` from cached `quota.json` when credentials are encrypted.
        std::fs::write(
            acc_dir.join("quota.json"),
            r#"{"account":{"email":"corp@example.com","plan":"enterprise"}}"#,
        )
        .unwrap();
        assert_eq!(
            login_command("relogin", Some(&staging)).args,
            vec!["login", "--enterprise"]
        );
        std::fs::write(
            acc_dir.join("quota.json"),
            r#"{"account":{"email":"me@example.com","plan":"personal"}}"#,
        )
        .unwrap();
        assert_eq!(
            login_command("relogin", Some(&staging)).args,
            vec!["login", "--personal"]
        );

        // Legacy `cli/secrets/traecli_auth.age` is also accepted.
        let legacy_staging = tmp.path().join("legacy_staging");
        std::fs::create_dir_all(legacy_staging.join("cli").join("secrets")).unwrap();
        std::fs::write(
            legacy_staging
                .join("cli")
                .join("secrets")
                .join("traecli_auth.age"),
            fake_age_file(1275),
        )
        .unwrap();
        assert!(has_isolated_login_credentials(&legacy_staging));

        // Symlinked `secrets` dir or `traecli_auth.age` must be rejected.
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside-secrets");
            std::fs::create_dir_all(&outside).unwrap();
            let outside_age = outside.join("traecli_auth.age");
            std::fs::write(&outside_age, fake_age_file(1275)).unwrap();

            let sym_dir_staging = tmp.path().join("sym-dir");
            std::fs::create_dir_all(&sym_dir_staging).unwrap();
            std::os::unix::fs::symlink(&outside, sym_dir_staging.join("secrets")).unwrap();
            assert!(!has_isolated_login_credentials(&sym_dir_staging));

            let sym_file_staging = tmp.path().join("sym-file");
            std::fs::create_dir_all(sym_file_staging.join("secrets")).unwrap();
            std::os::unix::fs::symlink(
                &outside_age,
                sym_file_staging.join("secrets").join("traecli_auth.age"),
            )
            .unwrap();
            assert!(!has_isolated_login_credentials(&sym_file_staging));
        }
    }

    #[test]
    fn encrypted_age_layout_migration_host_capture_and_pat_invalidation() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = test_mgr(&tmp);
        let agent = AgentId::builtin(super::super::ID);

        // 1. `normalize_profile_layout` migrates `cli/secrets/traecli_auth.age` -> `secrets/traecli_auth.age`,
        //    purges superseded `cli/auth.json` so it cannot shadow or resurrect on logout, and
        //    also purges superseded `cli/secrets/traecli_auth.age` when root already holds valid age auth.
        let prof = tmp.path().join("norm-age");
        std::fs::create_dir_all(prof.join("cli").join("secrets")).unwrap();
        let cli_age = prof.join("cli").join("secrets").join("traecli_auth.age");
        std::fs::write(&cli_age, fake_age_file(1275)).unwrap();
        let cli_auth = prof.join("cli").join("auth.json");
        std::fs::write(
            &cli_auth,
            r#"{"trae":{"user_email":"stale@example.com","login_method":"trae_tob_browser"}}"#,
        )
        .unwrap();
        normalize_profile_layout(&prof);
        assert!(has_nonempty_age_auth(&prof.join("secrets").join("traecli_auth.age")));
        assert!(!cli_age.exists());
        assert!(
            !cli_auth.exists(),
            "superseded cli/auth.json must be removed when root encrypted auth is active"
        );
        assert!(
            !prof.join("auth.json").exists(),
            "stale cli/auth.json must not shadow migrated encrypted secrets/traecli_auth.age"
        );

        // Even if root already holds encrypted auth and a stale `cli/secrets/traecli_auth.age` exists,
        // `normalize_profile_layout` removes the superseded legacy copy so `traecli logout` cannot resurrect it.
        std::fs::create_dir_all(prof.join("cli").join("secrets")).unwrap();
        std::fs::write(&cli_age, fake_age_file(900)).unwrap();
        normalize_profile_layout(&prof);
        assert!(!cli_age.exists());
        // Simulate `traecli logout` replacing root encrypted auth with an empty 58-byte payload:
        // subsequent normalization must NOT resurrect anything.
        std::fs::write(prof.join("secrets").join("traecli_auth.age"), fake_age_file(58)).unwrap();
        normalize_profile_layout(&prof);
        assert!(!has_isolated_login_credentials(&prof));

        // Even BEFORE `normalize_profile_layout` runs, if root has active `secrets/traecli_auth.age`
        // alongside a leftover `cli/auth.json`, `profile_auth_path`, `parse_profile_dir_identity`,
        // `is_enterprise_profile`, and `discover_exportable_profile_files` must ignore stale `cli/auth.json`.
        let unnorm_acc = tmp.path().join("unnorm-acc");
        let unnorm = unnorm_acc.join("home");
        std::fs::create_dir_all(unnorm.join("secrets")).unwrap();
        std::fs::create_dir_all(unnorm.join("cli")).unwrap();
        std::fs::write(unnorm.join("secrets").join("traecli_auth.age"), fake_age_file(1275)).unwrap();
        std::fs::write(
            unnorm.join("cli").join("auth.json"),
            r#"{"trae":{"user_email":"stale@example.com","login_method":"trae_tob_browser"}}"#,
        )
        .unwrap();
        std::fs::write(
            unnorm_acc.join("quota.json"),
            r#"{"account":{"email":"fresh@example.com","plan":"personal"}}"#,
        )
        .unwrap();
        std::fs::write(unnorm.join("traecli.toml"), "cli_auth_credentials_store = \"file\"\n").unwrap();
        assert!(profile_auth_path(&unnorm).is_none());
        assert_eq!(parse_profile_dir_identity(&unnorm).email, None);
        assert!(!is_enterprise_profile(&unnorm));
        assert_eq!(
            discover_exportable_profile_files(&unnorm, AccountAuthKind::Oauth),
            vec!["secrets/traecli_auth.age".to_string(), "traecli.toml".to_string()]
        );

        // 2. Host detection, SHA-256 matching & capture for encrypted `~/.trae/cli/secrets/traecli_auth.age`.
        let host_cli_secrets = mgr.home_dir().join(".trae").join("cli").join("secrets");
        std::fs::create_dir_all(&host_cli_secrets).unwrap();
        let host_age = host_cli_secrets.join("traecli_auth.age");

        // Logged-out 58-byte payload must report logged_in: false.
        std::fs::write(&host_age, fake_age_file(58)).unwrap();
        mgr.set_test_env(&[]);
        let st_logged_out = probe_native_status(&mgr, &[]);
        assert!(!st_logged_out.logged_in);
        assert!(!st_logged_out.has_local_oauth);
        assert!(capture_host(&mgr, &agent, "cap-empty", None).is_err());

        // Real encrypted host login is detected and captured into `<profile_home>/secrets/traecli_auth.age`.
        std::fs::write(&host_age, fake_age_file(1275)).unwrap();
        let st_logged_in = probe_native_status(&mgr, &[]);
        assert!(st_logged_in.logged_in);
        assert_eq!(st_logged_in.auth_method.as_deref(), Some("oauth"));
        assert!(st_logged_in.has_local_oauth);
        assert_eq!(st_logged_in.matched_account_id, None);

        // Explicit `TRAECLI_HOME` without credentials must not fall back to `~/.trae/cli/secrets/traecli_auth.age`.
        let isolated_cli = mgr.home_dir().join("empty-cli-home");
        std::fs::create_dir_all(&isolated_cli).unwrap();
        mgr.set_test_env(&[("TRAECLI_HOME", "~/empty-cli-home")]);
        assert!(!probe_native_status(&mgr, &[]).logged_in);

        // Unset `TRAECLI_HOME` captures encrypted host auth.
        mgr.set_test_env(&[]);
        let cap = capture_host(&mgr, &agent, "cap-age", Some("oauth")).unwrap();
        assert_eq!(cap.auth_kind, AccountAuthKind::Oauth);
        let dst_home = mgr.profile_home(&agent, "cap-age");
        assert!(has_nonempty_age_auth(&dst_home.join("secrets").join("traecli_auth.age")));
        assert!(!dst_home.join("auth.json").exists());
        assert!(std::fs::read_to_string(dst_home.join("traecli.toml"))
            .unwrap()
            .contains(r#"cli_auth_credentials_store = "file""#));

        // After capturing, `probe_native_status` matches the saved encrypted account by SHA-256
        // and surfaces its backfilled email & plan so the UI stops prompting to re-capture.
        let mut stored_cap = make_stored_account("cap-age", AccountAuthKind::Oauth, None);
        stored_cap.identity.email = Some("captured@example.com".into());
        stored_cap.identity.plan = Some("personal".into());
        let mut other_oauth = make_stored_account("other-age", AccountAuthKind::Oauth, None);
        other_oauth.identity.email = Some("other@example.com".into());
        let other_home = mgr.profile_home(&agent, &other_oauth.id);
        std::fs::create_dir_all(other_home.join("secrets")).unwrap();
        std::fs::write(
            other_home.join("secrets").join("traecli_auth.age"),
            fake_age_file(900),
        )
        .unwrap();
        let st_matched = probe_native_status(&mgr, &[other_oauth, stored_cap]);
        assert!(st_matched.logged_in);
        assert_eq!(st_matched.matched_account_id.as_deref(), Some("cap-age"));
        assert_eq!(st_matched.email.as_deref(), Some("captured@example.com"));
        assert_eq!(st_matched.plan.as_deref(), Some("personal"));

        // 3. PAT cache invalidation removes cached `secrets/traecli_auth.age` and `cli/secrets/traecli_auth.age`.
        let mut pat_acc = make_stored_account(
            "pat-age",
            AccountAuthKind::ApiKey,
            Some(ApiKeyConfig {
                api_key: "pat_v1".into(),
                base_url: "https://corp-v1.example".into(),
                ..Default::default()
            }),
        );
        let pat_home = mgr.profile_home(&agent, &pat_acc.id);
        on_profile_saved(&pat_acc, &pat_home).unwrap();
        std::fs::create_dir_all(pat_home.join("secrets")).unwrap();
        std::fs::create_dir_all(pat_home.join("cli").join("secrets")).unwrap();
        std::fs::write(
            pat_home.join("secrets").join("traecli_auth.age"),
            fake_age_file(1275),
        )
        .unwrap();
        std::fs::write(
            pat_home
                .join("cli")
                .join("secrets")
                .join("traecli_auth.age"),
            fake_age_file(1275),
        )
        .unwrap();
        pat_acc.api_config.as_mut().unwrap().api_key = "pat_v2".into();
        on_profile_saved(&pat_acc, &pat_home).unwrap();
        assert!(!pat_home.join("secrets").join("traecli_auth.age").exists());
        assert!(!pat_home
            .join("cli")
            .join("secrets")
            .join("traecli_auth.age")
            .exists());
    }
}
