//! Antigravity-specific multi-account driver helpers (`HostActive` Google OAuth file + global
//! keyring swaps, `gemini-api-key` isolated API-key profiles, and `agy acp --login`).

use crate::accounts::{
    decode_jwt_claims, AccountDriverCapabilities, AccountLaunchSpec, AccountManager,
    LoginCommandSpec, LoginTransport, SnapshotBundle, StoredAccount,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{AccountAuthKind, AccountIdentity, AccountIsolation, ErrorDetail};

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
    AccountDriverCapabilities {
        oauth_isolation: AccountIsolation::HostActive,
        supports_oauth: true,
        supports_api_key: true,
        supports_device_auth: false,
        supports_interactive_login: true,
    }
}

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset = Vec::new();
    let mut data_dir = None;
    let mut auth_method = None;

    match acc.auth_kind {
        AccountAuthKind::Oauth => {
            env_unset.extend(["GEMINI_API_KEY", "GOOGLE_API_KEY"].into_iter().map(String::from));
        }
        AccountAuthKind::ApiKey => {
            let dir = mgr.profile_home(&acc.agent, &acc.id);
            let _ = std::fs::create_dir_all(&dir);
            if let Some(cfg) = &acc.api_config {
                if !cfg.api_key.is_empty() {
                    env.insert("GEMINI_API_KEY".into(), cfg.api_key.clone());
                }
                if !cfg.base_url.is_empty() {
                    env.insert("GOOGLE_GEMINI_BASE_URL".into(), cfg.base_url.clone());
                }
                if !cfg.default_model.is_empty() {
                    env.insert("GEMINI_MODEL".into(), cfg.default_model.clone());
                }
                for (k, v) in &cfg.extra_env {
                    if !k.is_empty() {
                        env.insert(k.clone(), v.clone());
                    }
                }
            }
            auth_method = Some("gemini-api-key".into());
            data_dir = Some(dir);
        }
    }

    AccountLaunchSpec {
        env,
        env_unset,
        data_dir,
        auth_method,
        extra_fingerprint: None,
    }
}

pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    [
        ".gemini/antigravity-cli/antigravity-oauth-token",
        ".gemini/antigravity-cli/oauth_creds.json",
        ".gemini/antigravity-cli/google_accounts.json",
        ".gemini/oauth_creds.json",
        ".gemini/google_accounts.json",
    ]
    .into_iter()
    .map(|rel| (rel.to_string(), home_dir.join(rel)))
    .collect()
}

fn parse_antigravity_token_bytes(bytes: &[u8]) -> Option<AccountIdentity> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let email = v["id_token_email"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            v["token"]["id_token"]
                .as_str()
                .or_else(|| v["id_token"].as_str())
                .and_then(decode_jwt_claims)
                .and_then(|c| c["email"].as_str().filter(|s| !s.is_empty()).map(String::from))
        })?;
    let auth_method = v["auth_method"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from);
    Some(AccountIdentity {
        account_key: Some(email.clone()),
        email: Some(email),
        plan: auth_method,
        workspace: None,
    })
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    if let Some(bytes) = snap.decode_file("antigravity-oauth-token") {
        if let Some(id) = parse_antigravity_token_bytes(&bytes) {
            return id;
        }
    }
    for e in &snap.keyring {
        // Windows keeps it as service `gemini:antigravity`, account `antigravity`.
        if e.service.contains("antigravity-oauth-token")
            || e.account.contains("antigravity-oauth-token")
            || e.service.contains("jetski-standalone-oauth-token")
            || e.account.contains("jetski-standalone-oauth-token")
            || e.service == "gemini:antigravity"
        {
            if let Some(id) = parse_antigravity_token_bytes(&e.secret_bytes()) {
                return id;
            }
        }
    }
    if let Some(bytes) = snap.decode_file("google_accounts.json") {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(email) = v["active"].as_str().filter(|s| !s.is_empty()) {
                return AccountIdentity {
                    email: Some(email.to_string()),
                    account_key: Some(email.to_string()),
                    ..Default::default()
                };
            }
        }
    }
    AccountIdentity::default()
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &["GEMINI_API_KEY", "GOOGLE_API_KEY"]
}

pub(crate) fn native_env_override_detail() -> Option<(String, ErrorDetail)> {
    Some((
        "Host environment variables may override OAuth and are automatically isolated for managed accounts".into(),
        ErrorDetail::new("account.nativeEnvOverrideIsolated"),
    ))
}

pub(crate) fn login_command() -> LoginCommandSpec {
    LoginCommandSpec {
        args: vec!["acp".into(), "--login".into()],
        transport: LoginTransport::Piped,
        env_set: vec![],
        env_unset: vec!["GEMINI_API_KEY".into(), "GOOGLE_API_KEY".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{test_manager, SaveAccountRequest};
    use crate::keyring::KeyringEntry;
    use yi_proto::{AgentId, ApiKeyConfig};

    fn temp_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("yi");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        (tmp, base, home)
    }

    #[test]
    fn antigravity_api_key_resolves_isolated_with_gemini_method() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let agy = AgentId::builtin(crate::agents::antigravity::ID);
        let view = mgr
            .save(SaveAccountRequest {
                label: Some("AIza Key".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "AIza-test-key".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(agy.clone())
            })
            .unwrap();
        assert_eq!(view.isolation, AccountIsolation::Isolated);
        let res = mgr.resolve(&agy, Some(&view.id)).unwrap();
        assert_eq!(res.auth_method.as_deref(), Some("gemini-api-key"));
        assert_eq!(res.env.get("GEMINI_API_KEY").unwrap(), "AIza-test-key");
    }

    #[test]
    fn host_active_activate_swaps_and_saves_refreshed_snapshot() {
        let (_t, base, home) = temp_dirs();
        let agy_dir = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&agy_dir).unwrap();
        std::fs::write(
            agy_dir.join("antigravity-oauth-token"),
            r#"{"token":"tok_1","id_token_email":"u1@gmail.com","auth_method":"oauth-personal"}"#,
        )
        .unwrap();

        let mgr = test_manager(base, home);
        let agy = AgentId::builtin(crate::agents::antigravity::ID);
        let u1 = mgr.capture(&agy, None).unwrap();
        assert_eq!(u1.label, "u1@gmail.com");

        // Simulate login of u2 on host, then capture u2.
        std::fs::write(
            agy_dir.join("antigravity-oauth-token"),
            r#"{"token":"tok_2","id_token_email":"u2@gmail.com","auth_method":"oauth-personal"}"#,
        )
        .unwrap();
        let u2 = mgr.capture(&agy, None).unwrap();
        assert_eq!(
            mgr.active_account_id(&agy).as_deref(),
            Some(u2.id.as_str())
        );

        // Switch back to u1.
        let out = mgr.activate(&agy, &u1.id).unwrap();
        assert!(out.host_switched);
        let live = std::fs::read_to_string(agy_dir.join("antigravity-oauth-token")).unwrap();
        assert!(live.contains("u1@gmail.com"));

        // Export & import u2 as a new account.
        let bundle = mgr.export_bundle(&agy, &u2.id).unwrap();
        let u2_copy = mgr.import_bundle(bundle).unwrap();
        assert_ne!(u2_copy.id, u2.id);
    }

    #[test]
    fn antigravity_parse_host_identity_handles_gemini_scoped_keyring() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let agy = AgentId::builtin(crate::agents::antigravity::ID);
        let payload = serde_json::json!({
            "id_token_email": "alice@example.com",
            "auth_method": "consumer"
        })
        .to_string();

        // macOS / Linux layout: service="gemini", account="<appDataDir>/antigravity-oauth-token"
        let unix_snap = SnapshotBundle {
            keyring: vec![KeyringEntry::from_bytes(
                "gemini".into(),
                "/home/alice/.gemini/antigravity-cli/antigravity-oauth-token".into(),
                None,
                payload.as_bytes(),
            )],
            ..Default::default()
        };
        let unix_id = mgr.parse_host_identity(&agy, &unix_snap);
        assert_eq!(unix_id.email.as_deref(), Some("alice@example.com"));
        assert_eq!(unix_id.plan.as_deref(), Some("consumer"));

        // Windows go-keyring layout: TargetName="gemini:<path>\\antigravity-oauth-token"
        let win_snap = SnapshotBundle {
            keyring: vec![KeyringEntry::from_bytes(
                r"gemini:C:\Users\alice\.gemini\antigravity-cli\antigravity-oauth-token".into(),
                r"C:\Users\alice\.gemini\antigravity-cli\antigravity-oauth-token".into(),
                None,
                payload.as_bytes(),
            )],
            ..Default::default()
        };
        let win_id = mgr.parse_host_identity(&agy, &win_snap);
        assert_eq!(win_id.email.as_deref(), Some("alice@example.com"));

        // Current agy on Windows: TargetName="gemini:antigravity", UserName="antigravity"
        let win2_snap = SnapshotBundle {
            keyring: vec![KeyringEntry::from_bytes(
                "gemini:antigravity".into(),
                "antigravity".into(),
                None,
                payload.as_bytes(),
            )],
            ..Default::default()
        };
        assert_eq!(
            mgr.parse_host_identity(&agy, &win2_snap).email.as_deref(),
            Some("alice@example.com")
        );
    }
}
