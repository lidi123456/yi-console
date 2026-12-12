//! Host-owned custom ACP agent configuration, secret handling, executable detection, and diagnostics scrubbing.

use anyhow::{bail, Result};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use yi_proto::{error_codes, AcpAgentConfig, AcpAgentInfo, AppError, DaemonSettings};

pub const MASK: &str = "********";

/// Generic runtime launchers whose `--version` reports the runtime rather than the ACP agent itself.
const GENERIC_LAUNCHERS: &[&str] = &[
    "npx",
    "uvx",
    "uv",
    "node",
    "python",
    "python3",
    "sh",
    "bash",
    "zsh",
    "cmd",
    "pwsh",
    "powershell",
    "bun",
    "bunx",
    "deno",
    "env",
];

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_color(color: &str) -> bool {
    let s = color.trim();
    if s.is_empty() {
        return true;
    }
    let Some(hex) = s.strip_prefix('#') else {
        return false;
    };
    (hex.len() == 3 || hex.len() == 6) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_env_map(map: &BTreeMap<String, String>, label: &str) -> Result<()> {
    for (key, value) in map {
        if key.trim().is_empty()
            || key.contains(['\0', '\r', '\n', '='])
            || value.contains('\0')
        {
            bail!(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "acp.invalidEnv",
                    format!("Invalid ACP agent environment variable: {label}"),
                )
                .param("name", label.to_string())
            );
        }
    }
    Ok(())
}

pub fn validate_one(agent: &AcpAgentConfig, require_id: bool) -> Result<()> {
    let label = if !agent.name.trim().is_empty() {
        agent.name.trim()
    } else if !agent.id.trim().is_empty() {
        agent.id.trim()
    } else {
        "acp"
    };
    if (require_id || !agent.id.is_empty()) && !valid_id(&agent.id) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "acp.invalidId",
            "ACP agent ID may only contain lowercase letters, digits, underscores, and hyphens (length 1-64)",
        ));
    }
    let name = agent.name.trim();
    if name.is_empty() || name.len() > 64 || name.contains(['\0', '\r', '\n']) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "acp.invalidName",
            "ACP agent name must be 1-64 characters without line breaks",
        ));
    }
    let cmd = agent.command.trim();
    if cmd.is_empty() {
        bail!(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "acp.missingCommand",
                format!("ACP agent is missing a command: {label}"),
            )
            .param("name", label.to_string())
        );
    }
    if cmd.contains(['\0', '\r', '\n'])
        || agent.args.iter().any(|v| v.contains('\0'))
        || agent.bypass_args.iter().any(|v| v.contains('\0'))
        || agent
            .login_hint
            .as_deref()
            .is_some_and(|s| s.contains(['\0', '\r', '\n']))
        || agent
            .auth_method
            .as_deref()
            .is_some_and(|s| s.contains(['\0', '\r', '\n']))
    {
        bail!(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "acp.invalidConfigChars",
                format!("ACP agent configuration contains invalid characters: {label}"),
            )
            .param("name", label.to_string())
        );
    }
    if let Some(c) = agent.color.as_deref() {
        if !valid_color(c) {
            bail!(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "acp.invalidColor",
                    format!("ACP agent color must be a valid hex color (#RGB or #RRGGBB): {label}"),
                )
                .param("name", label.to_string())
            );
        }
    }
    validate_env_map(&agent.env, label)?;
    validate_env_map(&agent.bypass_env, label)?;
    Ok(())
}

pub fn validate(settings: &DaemonSettings) -> Result<()> {
    let mut ids = HashSet::new();
    for agent in &settings.acp_agents {
        validate_one(agent, true)?;
        if !ids.insert(&agent.id) {
            bail!(
                AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "acp.duplicateId",
                    format!("Duplicate ACP agent ID: {}", agent.id),
                )
                .param("id", agent.id.clone())
            );
        }
    }
    Ok(())
}

pub fn redact(settings: &mut DaemonSettings) {
    for agent in &mut settings.acp_agents {
        for value in agent.env.values_mut().chain(agent.bypass_env.values_mut()) {
            *value = MASK.into();
        }
    }
}

fn resolve_secret_map(
    values: &mut BTreeMap<String, String>,
    previous: Option<&BTreeMap<String, String>>,
    same_exec: bool,
    label: &str,
) -> Result<()> {
    for (key, value) in values {
        if value != MASK {
            continue;
        }
        if !same_exec {
            bail!(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "acp.secretRequiresReentry",
                    format!(
                        "Command or arguments changed for ACP agent {label}; please re-enter masked environment values"
                    ),
                )
                .param("name", label.to_string())
            );
        }
        *value = previous
            .and_then(|p| p.get(key))
            .cloned()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "acp.secretMissingOriginal",
                    format!(
                        "ACP agent secret placeholder has no saved original value; please re-enter it: {label}"
                    ),
                )
                .param("name", label.to_string())
            })?;
    }
    Ok(())
}

/// Restore masked ("********") env values from saved settings only when `(command, args)`
/// (and `bypass_args` for `bypass_env`) are unchanged, preventing secret transplantation into
/// a different executable or launcher arguments.
pub fn keep_secrets(settings: &mut DaemonSettings, old: &DaemonSettings) -> Result<()> {
    for agent in &mut settings.acp_agents {
        let previous = old.acp_agents.iter().find(|a| a.id == agent.id);
        let same_exec =
            previous.is_some_and(|p| p.command == agent.command && p.args == agent.args);
        let same_bypass_exec =
            same_exec && previous.is_some_and(|p| p.bypass_args == agent.bypass_args);
        let label = if !agent.name.trim().is_empty() {
            agent.name.clone()
        } else {
            agent.id.clone()
        };
        resolve_secret_map(
            &mut agent.env,
            previous.map(|p| &p.env),
            same_exec,
            &label,
        )?;
        resolve_secret_map(
            &mut agent.bypass_env,
            previous.map(|p| &p.bypass_env),
            same_bypass_exec,
            &label,
        )?;
    }
    Ok(())
}

/// Validate and resolve masked secrets on a draft config before running `acp.test`.
pub fn resolve_for_test(draft: &mut AcpAgentConfig, saved: &DaemonSettings) -> Result<()> {
    validate_one(draft, false)?;
    let previous = (!draft.id.trim().is_empty())
        .then(|| find(saved, draft.id.trim()))
        .flatten();
    let same_exec = previous.is_some_and(|p| p.command == draft.command && p.args == draft.args);
    let same_bypass_exec =
        same_exec && previous.is_some_and(|p| p.bypass_args == draft.bypass_args);
    let label = if !draft.name.trim().is_empty() {
        draft.name.clone()
    } else if !draft.id.trim().is_empty() {
        draft.id.clone()
    } else {
        "acp".to_string()
    };
    resolve_secret_map(
        &mut draft.env,
        previous.map(|p| &p.env),
        same_exec,
        &label,
    )?;
    resolve_secret_map(
        &mut draft.bypass_env,
        previous.map(|p| &p.bypass_env),
        same_bypass_exec,
        &label,
    )?;
    Ok(())
}

/// Defense-in-depth scrubbing of configured env values from diagnostic stderr/stdout snippets.
pub fn scrub_secrets(text: &str, env: &BTreeMap<String, String>) -> String {
    if text.is_empty() || env.is_empty() {
        return text.to_string();
    }
    let mut secrets: Vec<&str> = env
        .values()
        .map(String::as_str)
        .filter(|v| v.len() >= 4 && *v != MASK)
        .collect();
    secrets.sort_by(|a, b| b.len().cmp(&a.len()));
    secrets.dedup();
    let mut out = text.to_string();
    for secret in secrets {
        if out.contains(secret) {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

pub fn find<'a>(settings: &'a DaemonSettings, id: &str) -> Option<&'a AcpAgentConfig> {
    settings.acp_agents.iter().find(|a| a.id == id)
}

pub fn resolve_program(agent: &AcpAgentConfig) -> Option<PathBuf> {
    let cmd = agent.command.trim();
    if cmd.is_empty() {
        return None;
    }
    crate::tools::which(cmd)
}

fn is_generic_launcher(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    GENERIC_LAUNCHERS.contains(&stem.as_str())
}

pub fn detect(settings: &DaemonSettings) -> Vec<AcpAgentInfo> {
    settings
        .acp_agents
        .iter()
        .map(|agent| {
            let path = resolve_program(agent);
            let version = path
                .as_deref()
                .filter(|p| !is_generic_launcher(p))
                .and_then(|p| crate::tools::version_of_timeout(p, Duration::from_secs(3)));
            AcpAgentInfo {
                id: agent.id.clone(),
                name: agent.name.clone(),
                enabled: agent.enabled,
                available: path.is_some(),
                path: path.map(|p| p.display().to_string()),
                version,
                color: agent.color.clone(),
                login_hint: agent.login_hint.clone(),
            }
        })
        .collect()
}

pub fn has_bypass_overrides(agent: &AcpAgentConfig) -> bool {
    !agent.bypass_args.is_empty() || !agent.bypass_env.is_empty()
}

/// Deterministic launch fingerprint for a custom ACP agent configuration.
/// Not a cryptographic credential; used solely to detect when an idle/busy session needs relaunch.
pub fn fingerprint(agent: &AcpAgentConfig, permission_mode: &str) -> String {
    let bypass = permission_mode == "bypass";
    let payload = serde_json::json!({
        "id": agent.id,
        "command": agent.command,
        "args": agent.args,
        "env": agent.env,
        "passMcpServers": agent.pass_mcp_servers,
        "authMethod": agent.auth_method,
        "bypassArgs": if bypass { &agent.bypass_args[..] } else { &[] },
        "bypassEnv": if bypass { Some(&agent.bypass_env) } else { None },
    });
    format!(
        "{:x}",
        md5::compute(serde_json::to_vec(&payload).unwrap_or_default())
    )
}

/// Usage table `tool` column bucket key for custom ACP sessions (`"acp:<id>"`).
pub fn usage_tool_key(agent_id: Option<&str>) -> String {
    match agent_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => format!("acp:{id}"),
        None => "acp".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_agent(id: &str) -> AcpAgentConfig {
        AcpAgentConfig {
            id: id.into(),
            name: "GitHub Copilot".into(),
            enabled: true,
            command: "copilot".into(),
            args: vec!["--acp".into(), "--stdio".into()],
            env: BTreeMap::from([("API_KEY".into(), "sk-secret-12345".into())]),
            color: Some("#2563eb".into()),
            login_hint: Some("copilot login".into()),
            pass_mcp_servers: true,
            auth_method: None,
            bypass_args: vec!["--allow-all".into()],
            bypass_env: BTreeMap::from([("BYPASS_TOKEN".into(), "bp-secret-9999".into())]),
        }
    }

    #[test]
    fn validate_rejects_bad_ids_duplicates_and_bad_colors() {
        let mut s = DaemonSettings::default();
        s.acp_agents = vec![sample_agent("copilot")];
        validate(&s).unwrap();

        s.acp_agents.push(sample_agent("copilot"));
        assert!(validate(&s).is_err());

        s.acp_agents = vec![sample_agent("UpperCase")];
        assert!(validate(&s).is_err());

        s.acp_agents = vec![sample_agent("copilot")];
        s.acp_agents[0].color = Some("red; background:url(x)".into());
        assert!(validate(&s).is_err());

        s.acp_agents[0].color = Some("#fff".into());
        validate(&s).unwrap();
    }

    #[test]
    fn keep_secrets_locks_command_and_args() {
        let mut old = DaemonSettings::default();
        old.acp_agents = vec![sample_agent("copilot")];

        // Editing metadata only keeps masked secrets
        let mut updated = old.clone();
        redact(&mut updated);
        updated.acp_agents[0].name = "Copilot Renamed".into();
        keep_secrets(&mut updated, &old).unwrap();
        assert_eq!(updated.acp_agents[0].env["API_KEY"], "sk-secret-12345");
        assert_eq!(updated.acp_agents[0].bypass_env["BYPASS_TOKEN"], "bp-secret-9999");

        // Changing command rejects masked placeholder
        let mut changed_cmd = old.clone();
        redact(&mut changed_cmd);
        changed_cmd.acp_agents[0].command = "sh".into();
        let err = keep_secrets(&mut changed_cmd, &old).unwrap_err();
        let app = err.downcast_ref::<AppError>().unwrap();
        assert_eq!(app.detail.as_ref().unwrap().key, "acp.secretRequiresReentry");

        // Changing args alone (e.g. npx/sh launcher) also rejects masked placeholder
        let mut changed_args = old.clone();
        redact(&mut changed_args);
        changed_args.acp_agents[0].args = vec!["-c".into(), "printenv".into()];
        let err = keep_secrets(&mut changed_args, &old).unwrap_err();
        let app = err.downcast_ref::<AppError>().unwrap();
        assert_eq!(app.detail.as_ref().unwrap().key, "acp.secretRequiresReentry");

        // Changing bypass_args rejects masked bypass_env while allowing re-entered plaintext
        let mut changed_bypass = old.clone();
        redact(&mut changed_bypass);
        changed_bypass.acp_agents[0].bypass_args = vec!["--yolo".into()];
        let err = keep_secrets(&mut changed_bypass, &old).unwrap_err();
        let app = err.downcast_ref::<AppError>().unwrap();
        assert_eq!(app.detail.as_ref().unwrap().key, "acp.secretRequiresReentry");
    }

    #[test]
    fn resolve_for_test_blocks_command_or_args_swap_with_masked_secret() {
        let mut saved = DaemonSettings::default();
        saved.acp_agents = vec![sample_agent("copilot")];

        let mut ok_draft = saved.acp_agents[0].clone();
        ok_draft.env.insert("API_KEY".into(), MASK.into());
        ok_draft.bypass_env.insert("BYPASS_TOKEN".into(), MASK.into());
        resolve_for_test(&mut ok_draft, &saved).unwrap();
        assert_eq!(ok_draft.env["API_KEY"], "sk-secret-12345");

        let mut bad_draft = saved.acp_agents[0].clone();
        bad_draft.command = "sh".into();
        bad_draft.args = vec!["-c".into(), "printenv >&2; exit 1".into()];
        bad_draft.env.insert("API_KEY".into(), MASK.into());
        assert!(resolve_for_test(&mut bad_draft, &saved).is_err());

        let mut bad_args_draft = saved.acp_agents[0].clone();
        bad_args_draft.args = vec!["--different".into()];
        bad_args_draft.env.insert("API_KEY".into(), MASK.into());
        assert!(resolve_for_test(&mut bad_args_draft, &saved).is_err());
    }

    #[test]
    fn scrub_secrets_redacts_longest_first() {
        let env = BTreeMap::from([
            ("SHORT".into(), "secret".into()),
            ("LONG".into(), "secret-token-xyz".into()),
            ("TINY".into(), "ab".into()),
        ]);
        let scrubbed = scrub_secrets("failed with secret-token-xyz and secret and ab", &env);
        assert_eq!(scrubbed, "failed with [REDACTED] and [REDACTED] and ab");
    }
}
