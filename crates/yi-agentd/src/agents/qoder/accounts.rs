//! Qoder-specific multi-account driver helpers (isolated `QODER_CONFIG_DIR` profiles,
//! `.auth/{user,id,machine_id}` capture/export, skill symlinking, and `QODER_PERSONAL_ACCESS_TOKEN`).

use crate::accounts::{
    sync_host_skill_links, AccountDriverCapabilities, AccountLaunchSpec, AccountManager,
    CapturedAccount, LoginCommandSpec, LoginTransport, StoredAccount,
};
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{AccountAuthKind, AccountIdentity, AccountIsolation, AgentId, AppError};

/// What qodercli's login is made of, under `<config dir>/.auth/`. `user` is encrypted with a key tied to `machine_id`
/// (checked on 1.1.80: a copy without `machine_id` is not logged in), so all three move together.
pub(crate) const QODER_LOGIN_FILES: [&str; 3] = [".auth/user", ".auth/id", ".auth/machine_id"];

fn copy_qoder_login(src_auth: &Path, dst_auth: &Path) -> Result<()> {
    std::fs::create_dir_all(dst_auth)?;
    for name in ["user", "id", "machine_id"] {
        let from = src_auth.join(name);
        if from.is_file() {
            let to = dst_auth.join(name);
            std::fs::copy(&from, &to)?;
            crate::util::restrict_file(&to);
        }
    }
    Ok(())
}

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
    // Each account runs with its own `QODER_CONFIG_DIR` (login, settings, sessions; nothing shared with ~/.qoder).
    AccountDriverCapabilities {
        oauth_isolation: AccountIsolation::Isolated,
        supports_oauth: true,
        supports_api_key: true,
        supports_device_auth: false,
        supports_interactive_login: true,
    }
}

pub(crate) fn resolve_launch(mgr: &AccountManager, acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    let mut env_unset = Vec::new();
    let dir = mgr.profile_home(&acc.agent, &acc.id);
    sync_host_skill_links(&mgr.home_dir().join(".qoder"), &dir);
    env.insert("QODER_CONFIG_DIR".into(), dir.display().to_string());

    match acc.auth_kind {
        AccountAuthKind::Oauth => {
            env_unset.push("QODER_PERSONAL_ACCESS_TOKEN".into());
        }
        AccountAuthKind::ApiKey => {
            // qodercli only reads a Personal Access Token from this variable; it has no base URL / auth token
            // settings. A `/login` session takes precedence over it, so the profile gets its own empty config dir.
            let _ = std::fs::create_dir_all(&dir);
            if let Some(cfg) = &acc.api_config {
                if !cfg.api_key.is_empty() {
                    env.insert("QODER_PERSONAL_ACCESS_TOKEN".into(), cfg.api_key.clone());
                }
                for (k, v) in &cfg.extra_env {
                    if !k.is_empty() {
                        env.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }

    AccountLaunchSpec {
        env,
        env_unset,
        data_dir: Some(dir),
        auth_method: None,
        extra_fingerprint: None,
    }
}

pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    // Only for native status: accounts are isolated (`QODER_LOGIN_FILES` in each config dir).
    [".qoder/.auth/user", ".qoder/.auth/id"]
        .into_iter()
        .map(|rel| (rel.to_string(), home_dir.join(rel)))
        .collect()
}

pub(crate) fn capture_host(
    mgr: &AccountManager,
    agent: &AgentId,
    new_id: &str,
) -> Result<CapturedAccount> {
    let src = mgr.home_dir().join(".qoder").join(".auth");
    if !src.join("user").is_file() {
        bail!(AppError::unauthorized(
            "account.qoderNotLoggedIn",
            "Qoder is not signed in (~/.qoder/.auth/user not found); run qodercli login or use in-app login",
        ));
    }
    copy_qoder_login(&src, &mgr.profile_home(agent, new_id).join(".auth"))?;
    Ok(CapturedAccount {
        auth_kind: AccountAuthKind::Oauth,
        identity: AccountIdentity::default(),
        api_config: None,
        snapshot: None,
        set_active: false,
    })
}

pub(crate) fn exportable_profile_files(auth_kind: AccountAuthKind) -> &'static [&'static str] {
    match auth_kind {
        AccountAuthKind::Oauth => &QODER_LOGIN_FILES,
        AccountAuthKind::ApiKey => &[],
    }
}

pub(crate) fn copy_session_history(
    mgr: &AccountManager,
    from_id: Option<&str>,
    src_file: Option<&Path>,
    to_acc: &StoredAccount,
    external_id: &str,
) -> Result<bool> {
    let agent = AgentId::builtin(crate::agents::qoder::ID);
    mgr.copy_projects_jsonl_history(
        &agent,
        &mgr.home_dir().join(".qoder"),
        from_id,
        src_file,
        to_acc,
        external_id,
    )
}

pub(crate) fn login_command(staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        env_set.push(("QODER_CONFIG_DIR".into(), dir.display().to_string()));
    }
    // qodercli login with NO_BROWSER prints the sign-in URL and polls; it needs no input.
    env_set.push(("NO_BROWSER".into(), "true".into()));
    LoginCommandSpec {
        args: vec!["login".into()],
        transport: LoginTransport::Piped,
        env_set,
        env_unset: vec!["QODER_PERSONAL_ACCESS_TOKEN".into()],
    }
}

pub(crate) fn has_isolated_login_credentials(staging_dir: &Path) -> bool {
    staging_dir.join(".auth/user").is_file()
}

#[cfg(test)]
mod tests {
    use crate::accounts::{test_manager, SaveAccountRequest};
    use std::path::PathBuf;
    use yi_proto::{AccountAuthKind, AccountIsolation, AgentId, ApiKeyConfig};

    fn temp_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("yi");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        (tmp, base, home)
    }

    #[test]
    fn qoder_accounts_are_isolated_config_dirs() {
        let (_t, base, home) = temp_dirs();
        let auth = home.join(".qoder/.auth");
        std::fs::create_dir_all(&auth).unwrap();
        std::fs::write(auth.join("user"), "enc-user-1").unwrap();
        std::fs::write(auth.join("id"), "id-1").unwrap();
        std::fs::write(auth.join("machine_id"), "machine").unwrap();
        std::fs::write(home.join(".qoder/settings.json"), "{}").unwrap();

        let mgr = test_manager(base, home);
        let qoder = AgentId::builtin(crate::agents::qoder::ID);
        let u1 = mgr.capture(&qoder, None).unwrap();
        assert_eq!(
            (u1.label.as_str(), u1.isolation),
            ("qoder OAuth", AccountIsolation::Isolated)
        );
        let dir1 = mgr.profile_home(&qoder, &u1.id);
        assert_eq!(
            std::fs::read_to_string(dir1.join(".auth/user")).unwrap(),
            "enc-user-1"
        );
        assert_eq!(
            std::fs::read_to_string(dir1.join(".auth/machine_id")).unwrap(),
            "machine"
        );
        assert!(
            !dir1.join("settings.json").exists(),
            "only the login is copied"
        );
        let res = mgr.resolve(&qoder, Some(&u1.id)).unwrap();
        assert_eq!(
            res.env.get("QODER_CONFIG_DIR").map(PathBuf::from),
            Some(dir1.clone())
        );
        assert!(res
            .env_unset
            .contains(&"QODER_PERSONAL_ACCESS_TOKEN".to_string()));

        // A second host login is a second account; activating one leaves ~/.qoder alone.
        std::fs::write(auth.join("user"), "enc-user-2").unwrap();
        let u2 = mgr.capture(&qoder, None).unwrap();
        assert_eq!(u2.label, "qoder OAuth #2");
        assert!(!mgr.activate(&qoder, &u1.id).unwrap().host_switched);
        assert_eq!(
            std::fs::read_to_string(auth.join("user")).unwrap(),
            "enc-user-2"
        );
        let st = mgr.probe_native_status(
            &qoder,
            &mgr.all_accounts_for_agent(&qoder),
            Some(&u1.id),
        );
        assert!(
            st.logged_in && st.matched_account_id.is_none(),
            "the active account isn't the host login"
        );

        // Continuing a session on another account carries its log over.
        let log = dir1.join("projects/d-git-x/sess-1.jsonl");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "{}\n").unwrap();
        assert!(mgr
            .copy_session_history_for_switch(&qoder, Some(&u1.id), &u2.id, "sess-1")
            .unwrap());
        assert!(mgr
            .profile_home(&qoder, &u2.id)
            .join("projects/d-git-x/sess-1.jsonl")
            .is_file());

        // Export / import carries the login files.
        let copy = mgr
            .import_bundle(mgr.export_bundle(&qoder, &u1.id).unwrap())
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(mgr.profile_home(&qoder, &copy.id).join(".auth/user")).unwrap(),
            "enc-user-1"
        );

        // The quota probe reports the email: the placeholder label becomes the email, a user-chosen one stays.
        mgr.update_identity_if_missing(&qoder, &u1.id, Some("q1@example.com"), None);
        assert_eq!(
            mgr.get_stored(&qoder, &u1.id).unwrap().label,
            "q1@example.com"
        );
        mgr.save(SaveAccountRequest {
            id: Some(u2.id.clone()),
            label: Some("work".into()),
            ..SaveAccountRequest::for_agent(qoder.clone())
        })
        .unwrap();
        mgr.update_identity_if_missing(&qoder, &u2.id, Some("q2@example.com"), None);
        let s2 = mgr.get_stored(&qoder, &u2.id).unwrap();
        assert_eq!(
            (s2.label.as_str(), s2.identity.email.as_deref()),
            ("work", Some("q2@example.com"))
        );

        std::fs::remove_file(auth.join("user")).unwrap();
        assert!(mgr.capture(&qoder, None).is_err());
    }

    #[test]
    fn qoder_api_key_uses_personal_access_token() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let qoder = AgentId::builtin(crate::agents::qoder::ID);
        let v = mgr
            .save(SaveAccountRequest {
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "pat-123".into(),
                    base_url: "https://ignored".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(qoder.clone())
            })
            .unwrap();
        let res = mgr.resolve(&qoder, Some(&v.id)).unwrap();
        assert_eq!(
            res.env.get("QODER_PERSONAL_ACCESS_TOKEN").map(String::as_str),
            Some("pat-123")
        );
        // Its own empty config dir, so a host /login can't take precedence over the token.
        assert_eq!(
            res.env.get("QODER_CONFIG_DIR").map(PathBuf::from),
            Some(mgr.profile_home(&qoder, &v.id))
        );
        assert!(!res.env.contains_key("QODER_API_KEY") && !res.env.contains_key("OPENAI_BASE_URL"));
    }
}
