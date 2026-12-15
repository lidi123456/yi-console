//! CodeBuddy-specific multi-account driver helpers (`HostActive` extension auth file swaps
//! and `CODEBUDDY_*` API key env resolution).

use crate::accounts::{
    AccountDriverCapabilities, AccountLaunchSpec, SnapshotBundle, StoredAccount,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{AccountAuthKind, AccountIdentity, AccountIsolation};

/// CodeBuddy Code's login (checked on 2.167.0), relative to the home dir: `<data dir>/CodeBuddyExtension/Data/Public/auth/
/// <product.json authentication.id>.info`, with the data dir picked by OS from the home dir (not APPDATA / XDG).
/// The same file holds the CodeBuddy IDE extension's login, so switching accounts switches both.
pub(crate) const CODEBUDDY_AUTH_FILE: &str = if cfg!(windows) {
    "AppData/Local/CodeBuddyExtension/Data/Public/auth/Tencent-Cloud.coding-copilot.info"
} else if cfg!(target_os = "macos") {
    "Library/Application Support/CodeBuddyExtension/Data/Public/auth/Tencent-Cloud.coding-copilot.info"
} else {
    ".local/share/CodeBuddyExtension/Data/Public/auth/Tencent-Cloud.coding-copilot.info"
};

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
    // CodeBuddy has no `login` subcommand (sign-in is `/login` inside its TUI, a menu a pipe can't drive):
    // accounts come from capturing the host login.
    AccountDriverCapabilities {
        oauth_isolation: AccountIsolation::HostActive,
        supports_oauth: true,
        supports_api_key: true,
        supports_device_auth: false,
        supports_interactive_login: false,
    }
}

pub(crate) fn resolve_launch(acc: &StoredAccount) -> AccountLaunchSpec {
    let mut env = BTreeMap::new();
    if acc.auth_kind == AccountAuthKind::ApiKey {
        if let Some(cfg) = &acc.api_config {
            for (var, val) in [
                ("CODEBUDDY_API_KEY", &cfg.api_key),
                ("CODEBUDDY_AUTH_TOKEN", &cfg.auth_token),
                ("CODEBUDDY_BASE_URL", &cfg.base_url),
                ("CODEBUDDY_MODEL", &cfg.default_model),
            ] {
                if !val.is_empty() {
                    env.insert(var.into(), val.clone());
                }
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

pub(crate) fn host_auth_paths(home_dir: &Path) -> Vec<(String, PathBuf)> {
    vec![(
        CODEBUDDY_AUTH_FILE.to_string(),
        home_dir.join(CODEBUDDY_AUTH_FILE),
    )]
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    // {"account": {"uid", "nickname", ...}, "auth": {"accessToken", "domain", ...}, "accounts": [...]};
    // there is no email, the nickname stands in for it (as in the quota probe).
    let Some(v) = snap
        .decode_file(".info")
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    else {
        return AccountIdentity::default();
    };
    let s = |x: &serde_json::Value| x.as_str().filter(|s| !s.is_empty()).map(String::from);
    let a = &v["account"];
    AccountIdentity {
        email: s(&a["nickname"]),
        account_key: s(&a["uid"]).or_else(|| s(&a["uniqueUserId"])),
        workspace: s(&v["auth"]["domain"]),
        plan: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{test_manager, SaveAccountRequest};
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
    fn codebuddy_oauth_swaps_extension_auth_file() {
        let (_t, base, home) = temp_dirs();
        let file = home.join(CODEBUDDY_AUTH_FILE);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let login = |uid: &str, nick: &str| {
            serde_json::json!({"account": {"uid": uid, "nickname": nick}, "auth": {"accessToken": format!("tok-{uid}"), "domain": "www.codebuddy.cn"}, "accounts": []}).to_string()
        };
        std::fs::write(&file, login("u1", "alice")).unwrap();
        let mgr = test_manager(base, home);
        let cb = AgentId::builtin(crate::agents::codebuddy::ID);
        let a = mgr.capture(&cb, None).unwrap();
        assert_eq!(
            (
                a.label.as_str(),
                a.identity.account_key.as_deref(),
                a.identity.workspace.as_deref()
            ),
            ("alice", Some("u1"), Some("www.codebuddy.cn"))
        );

        std::fs::write(&file, login("u2", "bob")).unwrap();
        let b = mgr.capture(&cb, None).unwrap();
        let st = mgr.probe_native_status(&cb, &mgr.all_accounts_for_agent(&cb), Some(&b.id));
        assert_eq!(
            (st.logged_in, st.matched_account_id.as_deref()),
            (true, Some(b.id.as_str()))
        );

        assert!(mgr.activate(&cb, &a.id).unwrap().host_switched);
        assert!(std::fs::read_to_string(&file).unwrap().contains("tok-u1"));
        // b's snapshot kept what was live when it was swapped out.
        assert!(mgr.activate(&cb, &b.id).unwrap().host_switched);
        assert!(std::fs::read_to_string(&file).unwrap().contains("tok-u2"));
        assert!(!mgr.driver_capabilities(&cb).supports_interactive_login);
    }

    #[test]
    fn codebuddy_api_key_uses_its_own_variables() {
        let (_t, base, home) = temp_dirs();
        let mgr = test_manager(base, home);
        let cb = AgentId::builtin(crate::agents::codebuddy::ID);
        let v = mgr
            .save(SaveAccountRequest {
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "ck".into(),
                    base_url: "https://cb.example".into(),
                    default_model: "glm-4.7".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(cb.clone())
            })
            .unwrap();
        let env = mgr.resolve(&cb, Some(&v.id)).unwrap().env;
        assert_eq!(env.get("CODEBUDDY_API_KEY").map(String::as_str), Some("ck"));
        assert_eq!(
            env.get("CODEBUDDY_BASE_URL").map(String::as_str),
            Some("https://cb.example")
        );
        assert_eq!(
            env.get("CODEBUDDY_MODEL").map(String::as_str),
            Some("glm-4.7")
        );
        assert!(!env.contains_key("OPENAI_BASE_URL") && !env.contains_key("AUTH_TOKEN"));
    }
}
