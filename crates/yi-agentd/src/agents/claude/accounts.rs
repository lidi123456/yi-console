//! Claude-specific multi-account driver helpers (isolated `CLAUDE_CONFIG_DIR` profiles,
//! host capture, identity parsing, skill symlinking, and native status probing).

use crate::accounts::{
    find_matching_account, sync_host_skill_links, AccountDriverCapabilities, AccountLaunchSpec,
    AccountManager, CapturedAccount, LoginCommandSpec, LoginTransport, SnapshotBundle,
    StoredAccount,
};
use crate::keyring;
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yi_proto::{
    agent_ids, AccountAuthKind, AccountIdentity, AccountIsolation, AgentId, AppError, ErrorDetail,
    ToolNativeStatus,
};

pub(crate) fn driver_capabilities() -> AccountDriverCapabilities {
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
    sync_host_skill_links(&mgr.home_dir().join(".claude"), &dir);
    env.insert("CLAUDE_CONFIG_DIR".into(), dir.display().to_string());

    match acc.auth_kind {
        AccountAuthKind::Oauth => {
            env_unset.extend(
                [
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_AUTH_TOKEN",
                    "ANTHROPIC_BASE_URL",
                    "ANTHROPIC_MODEL",
                ]
                .into_iter()
                .map(String::from),
            );
        }
        AccountAuthKind::ApiKey => {
            let _ = std::fs::create_dir_all(&dir);
            if let Some(cfg) = &acc.api_config {
                if !cfg.api_key.is_empty() {
                    env.insert("ANTHROPIC_API_KEY".into(), cfg.api_key.clone());
                } else {
                    env_unset.push("ANTHROPIC_API_KEY".into());
                }
                if !cfg.auth_token.is_empty() {
                    env.insert("ANTHROPIC_AUTH_TOKEN".into(), cfg.auth_token.clone());
                } else {
                    env_unset.push("ANTHROPIC_AUTH_TOKEN".into());
                }
                if !cfg.base_url.is_empty() {
                    env.insert("ANTHROPIC_BASE_URL".into(), cfg.base_url.clone());
                } else {
                    env_unset.push("ANTHROPIC_BASE_URL".into());
                }
                if !cfg.default_model.is_empty() {
                    env.insert("ANTHROPIC_MODEL".into(), cfg.default_model.clone());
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
    vec![(
        ".claude/.credentials.json".to_string(),
        home_dir.join(".claude/.credentials.json"),
    )]
}

pub(crate) fn parse_host_identity(snap: &SnapshotBundle) -> AccountIdentity {
    if let Some(bytes) = snap.decode_file(".credentials.json") {
        return parse_claude_identity(&bytes, None);
    }
    AccountIdentity::default()
}

pub(crate) fn parse_profile_dir_identity(dir: &Path) -> AccountIdentity {
    let cred = std::fs::read(dir.join(".credentials.json")).unwrap_or_default();
    let meta = std::fs::read_to_string(dir.join(".claude.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    parse_claude_identity(&cred, meta.as_ref())
}

pub(crate) fn parse_claude_identity(
    cred_bytes: &[u8],
    dot_claude: Option<&serde_json::Value>,
) -> AccountIdentity {
    let mut ident = AccountIdentity::default();
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(cred_bytes) {
        ident.plan = v["claudeAiOauth"]["subscriptionType"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    if let Some(dot) = dot_claude {
        let oa = &dot["oauthAccount"];
        ident.email = oa["emailAddress"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
        ident.workspace = oa["organizationName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
        ident.account_key = oa["accountUuid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    ident
}

fn extract_claude_safe_meta(dot_claude_path: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(dot_claude_path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let mut out = serde_json::Map::new();
    for k in ["oauthAccount", "hasCompletedOnboarding", "userID"] {
        if let Some(val) = v.get(k) {
            out.insert(k.to_string(), val.clone());
        }
    }
    Some(serde_json::Value::Object(out))
}

pub(crate) fn native_env_override_vars() -> &'static [&'static str] {
    &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CONFIG_DIR",
    ]
}

pub(crate) fn probe_native_status(
    mgr: &AccountManager,
    accounts: &[StoredAccount],
) -> ToolNativeStatus {
    let env_override = mgr.present_env_overrides(native_env_override_vars());
    let dir = mgr.home_dir().join(".claude");
    let bytes = std::fs::read(dir.join(".credentials.json")).ok().or_else(|| {
        keyring::snapshot(&super::KEYRING_SPEC).ok().and_then(|k| {
            k.into_iter()
                .find(|e| !e.secret.is_empty())
                .map(|e| e.secret.into_bytes())
        })
    });
    let dot = extract_claude_safe_meta(&mgr.home_dir().join(".claude.json"));
    if let Some(bytes) = bytes {
        let ident = parse_claude_identity(&bytes, dot.as_ref());
        let matched = find_matching_account(accounts, &ident, AccountAuthKind::Oauth);
        ToolNativeStatus {
            logged_in: true,
            actual: None,
            auth_method: Some("oauth".into()),
            email: ident.email,
            plan: ident.plan,
            env_override,
            matched_account_id: matched,
            env_api_key_matched_id: None,
            has_local_oauth: true,
            detail: None,
            detail_i18n: None,
        }
    } else {
        let has_env = mgr.host_env("ANTHROPIC_API_KEY").is_some()
            || mgr.host_env("ANTHROPIC_AUTH_TOKEN").is_some();
        let (detail, detail_i18n) = if has_env {
            (
                Some("Using host environment variable ANTHROPIC_API_KEY / ANTHROPIC_AUTH_TOKEN".into()),
                Some(ErrorDetail::new("account.nativeEnvAnthropicKey")),
            )
        } else {
            (
                Some("No system ~/.claude login credentials detected".into()),
                Some(ErrorDetail::new("account.nativeNoClaudeCredentials")),
            )
        };
        ToolNativeStatus {
            logged_in: has_env,
            actual: None,
            auth_method: has_env.then(|| "env_api_key".into()),
            email: None,
            plan: None,
            env_override,
            matched_account_id: None,
            env_api_key_matched_id: None,
            has_local_oauth: false,
            detail,
            detail_i18n,
        }
    }
}

pub(crate) fn capture_host(
    mgr: &AccountManager,
    agent: &AgentId,
    new_id: &str,
) -> Result<CapturedAccount> {
    let src = mgr.home_dir().join(".claude");
    let mut cred_bytes = std::fs::read(src.join(".credentials.json")).ok();
    if cred_bytes.is_none() {
        if let Ok(kr) = keyring::snapshot(&super::KEYRING_SPEC) {
            if let Some(item) = kr.into_iter().find(|e| !e.secret.is_empty()) {
                cred_bytes = Some(item.secret.into_bytes());
            }
        }
    }
    let Some(bytes) = cred_bytes else {
        bail!(AppError::unauthorized(
            "account.claudeNotLoggedIn",
            "Claude is not signed in or no credentials were found on this host",
        ));
    };
    let dst = mgr.profile_home(agent, new_id);
    std::fs::create_dir_all(&dst)?;
    let cred_path = dst.join(".credentials.json");
    std::fs::write(&cred_path, &bytes)?;
    crate::util::restrict_file(&cred_path);

    let dot_claude_src = mgr.home_dir().join(".claude.json");
    let dot_claude_meta = extract_claude_safe_meta(&dot_claude_src);
    if let Some(meta) = &dot_claude_meta {
        let meta_path = dst.join(".claude.json");
        std::fs::write(&meta_path, serde_json::to_string_pretty(meta)?)?;
        crate::util::restrict_file(&meta_path);
    }
    let identity = parse_claude_identity(&bytes, dot_claude_meta.as_ref());
    Ok(CapturedAccount {
        auth_kind: AccountAuthKind::Oauth,
        identity,
        api_config: None,
        snapshot: None,
        set_active: false,
    })
}

pub(crate) fn exportable_profile_files(auth_kind: AccountAuthKind) -> &'static [&'static str] {
    match auth_kind {
        AccountAuthKind::Oauth => &[".credentials.json", ".claude.json"],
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
    let agent = AgentId::builtin(agent_ids::CLAUDE);
    mgr.copy_projects_jsonl_history(
        &agent,
        &mgr.home_dir().join(".claude"),
        from_id,
        src_file,
        to_acc,
        external_id,
    )
}

pub(crate) fn login_command(staging_dir: Option<&Path>) -> LoginCommandSpec {
    let mut env_set = Vec::new();
    if let Some(dir) = staging_dir {
        env_set.push(("CLAUDE_CONFIG_DIR".into(), dir.display().to_string()));
    }
    LoginCommandSpec {
        args: vec!["auth".into(), "login".into()],
        transport: LoginTransport::Pty,
        env_set,
        env_unset: vec![
            "ANTHROPIC_API_KEY".into(),
            "ANTHROPIC_AUTH_TOKEN".into(),
            "ANTHROPIC_BASE_URL".into(),
        ],
    }
}

pub(crate) fn has_isolated_login_credentials(staging_dir: &Path) -> bool {
    staging_dir.join(".credentials.json").is_file()
}

#[cfg(test)]
mod tests {
    use crate::accounts::{test_manager, SaveAccountRequest};
    use yi_proto::{agent_ids, AccountAuthKind, AgentId, ApiKeyConfig};

    #[test]
    fn isolated_claude_and_qoder_accounts_link_host_skills_and_unlink_safely_on_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let home = tmp.path().join("home");

        let claude_host_skill = home.join(".claude/skills/my-skill/SKILL.md");
        let claude_host_cmd = home.join(".claude/commands/my-cmd.md");
        let qoder_host_skill = home.join(".qoder/skills/q-skill/SKILL.md");
        std::fs::create_dir_all(claude_host_skill.parent().unwrap()).unwrap();
        std::fs::create_dir_all(claude_host_cmd.parent().unwrap()).unwrap();
        std::fs::create_dir_all(qoder_host_skill.parent().unwrap()).unwrap();
        std::fs::write(&claude_host_skill, "---\nname: my-skill\n---\n").unwrap();
        std::fs::write(&claude_host_cmd, "# cmd\n").unwrap();
        std::fs::write(&qoder_host_skill, "---\nname: q-skill\n---\n").unwrap();

        let mgr = test_manager(base, home);
        let claude = AgentId::builtin(agent_ids::CLAUDE);
        let qoder = AgentId::builtin(agent_ids::QODER);
        let c_acc = mgr
            .save(SaveAccountRequest {
                label: Some("Claude API".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-ant".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(claude.clone())
            })
            .unwrap();
        let q_acc = mgr
            .save(SaveAccountRequest {
                label: Some("Qoder PAT".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "q-pat".into(),
                    ..Default::default()
                }),
                ..SaveAccountRequest::for_agent(qoder.clone())
            })
            .unwrap();

        let c_resolved = mgr.resolve(&claude, Some(&c_acc.id)).unwrap();
        let c_dir = std::path::PathBuf::from(c_resolved.env.get("CLAUDE_CONFIG_DIR").unwrap());
        assert!(c_dir.join("skills/my-skill/SKILL.md").is_file());
        assert!(c_dir.join("commands/my-cmd.md").is_file());

        let q_resolved = mgr.resolve(&qoder, Some(&q_acc.id)).unwrap();
        let q_dir = std::path::PathBuf::from(q_resolved.env.get("QODER_CONFIG_DIR").unwrap());
        assert!(q_dir.join("skills/q-skill/SKILL.md").is_file());

        mgr.delete(&claude, &c_acc.id).unwrap();
        mgr.delete(&qoder, &q_acc.id).unwrap();
        assert!(!c_dir.exists());
        assert!(!q_dir.exists());
        assert!(
            claude_host_skill.is_file(),
            "deleting isolated Claude account must preserve host skills"
        );
        assert!(
            claude_host_cmd.is_file(),
            "deleting isolated Claude account must preserve host commands"
        );
        assert!(
            qoder_host_skill.is_file(),
            "deleting isolated Qoder account must preserve host skills"
        );
    }
}
