//! Kiro-specific multi-account driver helpers (SQLite `data.sqlite3` `auth_kv`/`state` row
//! snapshot & transactional restore, `kiro-cli whoami` email cache, device-code login, and `KIRO_API_KEY`).

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, AccountManager, DbRow, LoginCommandSpec,
    LoginTransport, SnapshotBundle, StoredAccount,
};
use anyhow::{bail, Result};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use yi_proto::{
    error_codes, AccountAuthKind, AccountIdentity, AccountIsolation, AppError,
};

/// `state` rows of Kiro's database that belong to the login (Identity Center start URL and region, selected profile).
const KIRO_STATE_KEYS: [&str; 3] = [
    "auth.idc.start-url",
    "auth.idc.region",
    "api.codewhisperer.profile",
];

/// Emails `kiro-cli whoami` reported, by a hash of the token rows (Kiro's login rows don't hold the email).
static KIRO_EMAILS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

fn kiro_token_key(snap: &SnapshotBundle) -> Option<String> {
    let mut h = Sha256::new();
    let mut any = false;
    for r in snap
        .db_rows
        .iter()
        .filter(|r| r.table == "auth_kv" && r.key.ends_with(":token"))
    {
        h.update(r.key.as_bytes());
        h.update(r.text.as_deref().unwrap_or_default().as_bytes());
        any = true;
    }
    any.then(|| h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn kiro_cached_email(snap: &SnapshotBundle) -> Option<String> {
    KIRO_EMAILS
        .lock()
        .unwrap()
        .get(&kiro_token_key(snap)?)
        .cloned()
}

/// Ask `kiro-cli whoami --format json` who is signed in, with HOME and the data dirs pointed at `home`
/// (None: the host's own). Blocking, at most 15s.
fn run_kiro_whoami(home: Option<&Path>) -> Option<String> {
    let program = crate::tools::resolve_agent_binary(crate::agents::kiro::ID, crate::agents::kiro::BINARY_NAMES, &yi_proto::DaemonSettings::default())?;
    let args = [
        "whoami".to_string(),
        "--format".to_string(),
        "json".to_string(),
    ];
    let mut cmd = crate::adapters::std_command(&program, &args);
    if let Some(h) = home {
        cmd.env("HOME", h)
            .env("USERPROFILE", h)
            .env("APPDATA", h.join("AppData/Roaming"))
            .env("LOCALAPPDATA", h.join("AppData/Local"))
            .env("XDG_DATA_HOME", h.join(".local/share"))
            .env("XDG_CONFIG_HOME", h.join(".config"))
            .env_remove("HOMEDRIVE")
            .env_remove("HOMEPATH");
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    let v: serde_json::Value =
        serde_json::from_str(out.lines().find(|l| l.trim_start().starts_with('{'))?).ok()?;
    v["email"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Kiro's SQLite database: `<data dir>/kiro-cli/data.sqlite3` (`dirs::data_local_dir`, so XDG_DATA_HOME on Linux).
pub(crate) fn kiro_db_path(home_dir: &Path) -> PathBuf {
    if cfg!(windows) {
        return home_dir.join("AppData/Local/kiro-cli/data.sqlite3");
    }
    if cfg!(target_os = "macos") {
        return home_dir.join("Library/Application Support/kiro-cli/data.sqlite3");
    }
    // Only the real home follows XDG_DATA_HOME (tests point home_dir elsewhere).
    let xdg = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    match xdg {
        Some(x) if home_dir == crate::paths::home() => x.join("kiro-cli/data.sqlite3"),
        _ => home_dir.join(".local/share/kiro-cli/data.sqlite3"),
    }
}

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
    // `kiro-cli login` opens an arrow-key menu (Builder ID / Google / GitHub / organization) a pipe can't drive;
    // `--license free --use-device-flow` goes straight to the Builder ID device code. Other sign-ins: capture.
    AccountDriverCapabilities {
        oauth_isolation: AccountIsolation::HostActive,
        supports_oauth: true,
        supports_api_key: true,
        supports_device_auth: true,
        supports_interactive_login: false,
    }
}

pub(crate) fn resolve_launch(acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    if acc.auth_kind == AccountAuthKind::ApiKey {
        // kiro-cli's headless API key auth; it has no base URL / auth token / model variables.
        if let Some(cfg) = &acc.api_config {
            if !cfg.api_key.is_empty() {
                env.insert("KIRO_API_KEY".into(), cfg.api_key.clone());
            }
            for (k, v) in &cfg.extra_env {
                if !k.is_empty() {
                    env.insert(k.clone(), v.clone());
                }
            }
        }
    }
    AccountLaunchSpec {
        env,
        ..Default::default()
    }
}

/// Login rows of Kiro (checked on kiro-cli 2.35 / 2.37): tokens and the OIDC client registration
/// are `auth_kv` rows `kirocli:*`, and the Identity Center start URL / region / chosen profile
/// are `state` rows. Nothing is captured without a token row, so leftover state alone doesn't count.
pub(crate) fn take_db_rows(home_dir: &Path) -> Result<Vec<DbRow>> {
    let path = kiro_db_path(home_dir);
    if !path.is_file() {
        return Ok(vec![]);
    }
    let conn = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| {
            AppError::i18n(
                "account.kiroDbOpenFailed",
                format!("Failed to open Kiro database: {e}"),
            )
            .param("cause", e.to_string())
        })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let read = |table: &str, filter: &str, params: &[&str]| -> Result<Vec<DbRow>> {
        let sql = format!("SELECT key, value FROM {table} WHERE {filter}");
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            // An older or not yet migrated database without the table.
            Err(_) => return Ok(vec![]),
        };
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            let key: String = r.get(0)?;
            let (text, blob) = match r.get_ref(1)? {
                rusqlite::types::ValueRef::Text(t) => {
                    (Some(String::from_utf8_lossy(t).into_owned()), None)
                }
                rusqlite::types::ValueRef::Blob(b) => (
                    None,
                    Some(base64::engine::general_purpose::STANDARD.encode(b)),
                ),
                rusqlite::types::ValueRef::Integer(i) => (Some(i.to_string()), None),
                rusqlite::types::ValueRef::Real(f) => (Some(f.to_string()), None),
                rusqlite::types::ValueRef::Null => (None, None),
            };
            Ok(DbRow {
                table: table.to_string(),
                key,
                text,
                blob,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    };
    let auth = read("auth_kv", "key LIKE 'kirocli:%'", &[])?;
    if !auth.iter().any(|r| r.key.ends_with(":token")) {
        return Ok(vec![]);
    }
    let mut out = auth;
    out.extend(read("state", "key IN (?1, ?2, ?3)", &KIRO_STATE_KEYS)?);
    Ok(out)
}

/// Replace Kiro's login rows with `rows` in one transaction (empty `rows`: sign out).
pub(crate) fn restore_db_rows(home_dir: &Path, rows: &[DbRow]) -> Result<()> {
    let path = kiro_db_path(home_dir);
    if !path.is_file() {
        if rows.is_empty() {
            return Ok(());
        }
        let path_str = path.display().to_string();
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "account.kiroDbNotFound",
            format!("Kiro database not found at {path_str}; run kiro-cli once on this machine first"),
        )
        .param("path", path_str));
    }
    let mut conn = rusqlite::Connection::open(&path).map_err(|e| {
        AppError::i18n(
            "account.kiroDbOpenFailed",
            format!("Failed to open Kiro database: {e}"),
        )
        .param("cause", e.to_string())
    })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM auth_kv WHERE key LIKE 'kirocli:%'", [])?;
    tx.execute("DELETE FROM state WHERE key IN (?1, ?2, ?3)", KIRO_STATE_KEYS)?;
    for r in rows {
        let table = match r.table.as_str() {
            "auth_kv" if r.key.starts_with("kirocli:") => "auth_kv",
            "state" if KIRO_STATE_KEYS.contains(&r.key.as_str()) => "state",
            _ => {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "account.kiroInvalidRecord",
                    format!("Invalid Kiro credential record: {}.{}", r.table, r.key),
                )
                .param("table", r.table.as_str())
                .param("key", r.key.as_str()));
            }
        };
        let sql = format!("INSERT OR REPLACE INTO {table} (key, value) VALUES (?1, ?2)");
        match (&r.text, &r.blob) {
            (_, Some(b64)) => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "account.snapshotDecodeFailed",
                            format!("Failed to decode credential snapshot: {e}"),
                        )
                        .param("cause", e.to_string())
                    })?;
                tx.execute(&sql, rusqlite::params![r.key, bytes])?;
            }
            (Some(t), None) => {
                tx.execute(&sql, rusqlite::params![r.key, t])?;
            }
            (None, None) => {
                tx.execute(&sql, rusqlite::params![r.key, rusqlite::types::Null])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Remember who `snap` is signed in as (`kiro-cli whoami`), unless already known. `home` is where that
/// login lives (None: the host). The real home only: tests point `home_dir` elsewhere and must not run kiro-cli.
pub(crate) fn learn_kiro_email(mgr: &AccountManager, snap: &SnapshotBundle, home: Option<&Path>) {
    if home.is_none() && mgr.home_dir() != crate::paths::home() {
        return;
    }
    let Some(key) = kiro_token_key(snap) else {
        return;
    };
    if KIRO_EMAILS.lock().unwrap().contains_key(&key) {
        return;
    }
    if let Some(email) = run_kiro_whoami(home) {
        KIRO_EMAILS.lock().unwrap().insert(key, email);
    }
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    // The token rows carry no email: `learn_kiro_email` asks `kiro-cli whoami` once per login and caches it.
    // The workspace says how it signed in.
    let json = |key: &str| {
        snap.db_rows
            .iter()
            .find(|r| r.table == "auth_kv" && r.key == key)
            .and_then(|r| r.text.as_deref())
            .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
    };
    let workspace = if let Some(t) = json("kirocli:odic:token") {
        match t["start_url"].as_str().filter(|s| !s.is_empty()) {
            Some(u) if !u.contains("view.awsapps.com/start") => Some(u.to_string()),
            _ => Some("Builder ID".to_string()),
        }
    } else if json("kirocli:social:token").is_some() {
        Some("Google / GitHub".to_string())
    } else if json("kirocli:external-idp:token").is_some() {
        Some("External IdP".to_string())
    } else {
        None
    };
    let email = kiro_cached_email(snap);
    AccountIdentity {
        account_key: email.clone(),
        email,
        workspace,
        plan: None,
    }
}

pub(crate) fn login_command() -> LoginCommandSpec {
    LoginCommandSpec {
        args: vec![
            "login".into(),
            "--license".into(),
            "free".into(),
            "--use-device-flow".into(),
        ],
        transport: LoginTransport::Pty,
        env_set: vec![],
        env_unset: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::test_manager;
    use yi_proto::{AgentId};

    fn temp_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("yi");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        (tmp, base, home)
    }

    #[test]
    fn kiro_identity_uses_the_whoami_email_of_that_login() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let kiro = AgentId::builtin(crate::agents::kiro::ID);
        let row = |t: &str| DbRow {
            table: "auth_kv".into(),
            key: "kirocli:odic:token".into(),
            text: Some(t.into()),
            blob: None,
        };
        let snap_a = SnapshotBundle {
            db_rows: vec![row("{\"access_token\":\"a\"}")],
            ..Default::default()
        };
        let snap_b = SnapshotBundle {
            db_rows: vec![row("{\"access_token\":\"b\"}")],
            ..Default::default()
        };
        KIRO_EMAILS
            .lock()
            .unwrap()
            .insert(kiro_token_key(&snap_a).unwrap(), "a@acme.com".into());
        let id = mgr.parse_host_identity(&kiro, &snap_a);
        assert_eq!(
            (id.email.as_deref(), id.account_key.as_deref()),
            (Some("a@acme.com"), Some("a@acme.com"))
        );
        assert!(
            mgr.parse_host_identity(&kiro, &snap_b).email.is_none(),
            "another login isn't that email"
        );
        // Not the real home: no kiro-cli run, nothing learned.
        learn_kiro_email(&mgr, &snap_b, None);
        assert!(kiro_cached_email(&snap_b).is_none());
    }

    fn kiro_db(mgr: &AccountManager) -> rusqlite::Connection {
        let path = kiro_db_path(mgr.home_dir());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS auth_kv (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE IF NOT EXISTS state (key TEXT PRIMARY KEY, value BLOB);",
        )
        .unwrap();
        c
    }

    fn kiro_login(c: &rusqlite::Connection, token_key: &str, token: &str, start_url: Option<&str>) {
        c.execute("DELETE FROM auth_kv WHERE key LIKE 'kirocli:%'", [])
            .unwrap();
        c.execute("DELETE FROM state WHERE key LIKE 'auth.idc.%'", [])
            .unwrap();
        c.execute(
            "INSERT INTO auth_kv VALUES (?1, ?2)",
            rusqlite::params![token_key, token],
        )
        .unwrap();
        c.execute(
            "INSERT INTO auth_kv VALUES ('kirocli:odic:device-registration', '{\"client_id\":\"c\"}')",
            [],
        )
        .unwrap();
        if let Some(u) = start_url {
            c.execute(
                "INSERT INTO state VALUES ('auth.idc.start-url', ?1)",
                rusqlite::params![u.as_bytes()],
            )
            .unwrap();
        }
    }

    fn kiro_value(c: &rusqlite::Connection, table: &str, key: &str) -> Option<String> {
        c.query_row(
            &format!("SELECT CAST(value AS TEXT) FROM {table} WHERE key = ?1"),
            [key],
            |r| r.get(0),
        )
        .ok()
    }

    #[test]
    fn kiro_swaps_login_rows_in_sqlite() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let kiro = AgentId::builtin(crate::agents::kiro::ID);
        let c = kiro_db(&mgr);
        c.execute("INSERT INTO state VALUES ('telemetryClientId', 'keep-me')", [])
            .unwrap();
        // No token row: not logged in, even with leftover state.
        c.execute("INSERT INTO state VALUES ('auth.idc.region', 'us-east-1')", [])
            .unwrap();
        assert!(mgr.capture(&kiro, None).is_err());

        let org = "https://acme.awsapps.com/start";
        kiro_login(
            &c,
            "kirocli:odic:token",
            &format!("{{\"access_token\":\"t-org\",\"start_url\":\"{org}\"}}"),
            Some(org),
        );
        let a = mgr.capture(&kiro, None).unwrap();
        assert_eq!(
            (a.label.as_str(), a.identity.workspace.as_deref()),
            (org, Some(org))
        );

        kiro_login(
            &c,
            "kirocli:social:token",
            "{\"access_token\":\"t-social\"}",
            None,
        );
        let b = mgr.capture(&kiro, None).unwrap();
        assert_eq!(b.identity.workspace.as_deref(), Some("Google / GitHub"));

        assert!(mgr.activate(&kiro, &a.id).unwrap().host_switched);
        assert!(kiro_value(&c, "auth_kv", "kirocli:odic:token")
            .unwrap()
            .contains("t-org"));
        assert_eq!(kiro_value(&c, "auth_kv", "kirocli:social:token"), None);
        assert_eq!(
            kiro_value(&c, "state", "auth.idc.start-url").as_deref(),
            Some(org)
        );
        assert!(mgr.activate(&kiro, &b.id).unwrap().host_switched);
        assert!(kiro_value(&c, "auth_kv", "kirocli:social:token")
            .unwrap()
            .contains("t-social"));
        assert_eq!(kiro_value(&c, "auth_kv", "kirocli:odic:token"), None);
        assert_eq!(kiro_value(&c, "state", "auth.idc.start-url"), None);
        // Signing out before an in-app login only drops the login rows.
        mgr.clear_host_live(&kiro).unwrap();
        assert_eq!(
            kiro_value(&c, "auth_kv", "kirocli:odic:device-registration"),
            None
        );
        assert_eq!(
            kiro_value(&c, "state", "telemetryClientId").as_deref(),
            Some("keep-me")
        );

        // The probe's email replaces the workspace label.
        mgr.update_identity_if_missing(&kiro, &a.id, Some("dev@acme.com"), None);
        assert_eq!(
            mgr.get_stored(&kiro, &a.id).unwrap().label,
            "dev@acme.com"
        );
    }
}
