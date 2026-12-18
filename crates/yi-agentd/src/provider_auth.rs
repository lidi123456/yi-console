//! Generic multi-provider credential helpers (secret masking, CLI token validation,
//! catalog env-var discovery, summary label formatting, and bounded CLI execution).
//!
//! Each multi-provider AI agent implements `AgentProviderAuth` inside
//! `crates/yi-agentd/src/agents/<name>/provider_auth.rs`.
//!
//! Production code in this module MUST remain 100% free of concrete AI agent branches
//! (guarded by `provider_auth::tests::provider_auth_core_contains_zero_concrete_agent_branches`).

use anyhow::{bail, Result};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use yi_proto::{error_codes, AppError, ProviderCatalogEntry, ProviderCredentialView};

pub const MAX_IMPORT_BYTES: usize = 1024 * 1024;
pub const DEFAULT_PROVIDER_CLI_TIMEOUT: Duration = Duration::from_secs(30);

/// Active OAuth credential read strictly host-side for quota probing (never exposed over RPC).
#[derive(Debug, Clone)]
pub struct ActiveOAuthToken {
    pub access: String,
    pub account_id: Option<String>,
}

/// PTY / stdin response written to a running interactive login CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPtyReply {
    /// Write the string followed by a line terminator (`\r` on PTY, `\n` on pipe).
    Line(String),
    /// Write exact raw bytes/keystrokes without appending a carriage return or newline
    /// (needed for single-key TUI confirmation prompts that accept `y`/`n` immediately).
    Raw(String),
}

/// Stateful PTY output responder: given `(clean_line, lowercase_line)`, returns an optional reply.
pub type LoginPtyResponder = Box<dyn FnMut(&str, &str) -> Option<LoginPtyReply> + Send>;

/// CLI launch specification returned by `AgentProviderAuth::prepare_login`.
#[derive(Default)]
pub struct ProviderLoginLaunch {
    pub args: Vec<String>,
    /// Extra environment variables applied to the provider login PTY process.
    pub env_set: Vec<(String, String)>,
    /// One-shot automatic PTY prompt answers: `(lowercase_needle, answer_line)`.
    pub auto_answers: Vec<(String, String)>,
    /// Optional stateful PTY line responder (takes precedence over `auto_answers` when set).
    pub pty_responder: Option<LoginPtyResponder>,
    /// Intercept browser-open invocations (on Unix via a private `BROWSER`/`xdg-open` shim) so CLIs
    /// that open a browser without printing the OAuth URL still surface the link in the UI and allow
    /// pasting a redirected localhost callback URL from a remote machine.
    pub capture_browser_url: bool,
}

/// Optional UI/input directives extracted from a provider login CLI output line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginOutputAction {
    /// Structured inline error message (e.g. TUI validation/fatal line).
    pub input_error: Option<String>,
    /// Override whether this output line asks the user for manual stdin input.
    pub needs_manual_input: Option<bool>,
}

/// Standardized error returned when an agent does not implement `AgentProviderAuth`.
pub fn err_provider_auth_unsupported(agent_id: &str) -> AppError {
    AppError::unsupported(
        "account.providerAuthUnsupported",
        format!("Provider credential management is not supported for {agent_id}"),
    )
    .param("tool", agent_id)
    .param("agent", agent_id)
}

/// Resolve a friendly display name for `provider_id` using an agent's catalog, falling back to title-case.
pub fn provider_display_name_in_catalog(
    catalog: &[ProviderCatalogEntry],
    provider_id: &str,
) -> String {
    for c in catalog {
        if c.id.eq_ignore_ascii_case(provider_id) {
            return c.name.clone();
        }
    }
    provider_id
        .split(['-', '_'])
        .filter(|s| !s.is_empty())
        .map(|part| {
            let mut chs = part.chars();
            match chs.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chs.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Format a concise summary label (`"A"`, `"A, B"`, or `"A, B +N"`) from deduplicated provider names.
pub fn format_provider_names_label(names: &[String]) -> Option<String> {
    match names.len() {
        0 => None,
        1 => Some(names[0].clone()),
        2 => Some(format!("{}, {}", names[0], names[1])),
        n => Some(format!("{}, {} +{}", names[0], names[1], n - 2)),
    }
}

/// Build `(credential_count, active_providers_label)` prioritizing active credentials.
pub fn summarize_credentials(creds: &[ProviderCredentialView]) -> (usize, Option<String>) {
    if creds.is_empty() {
        return (0, None);
    }
    let mut names: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for c in creds.iter().filter(|c| c.active).chain(creds.iter()) {
        let key = c.provider_id.to_ascii_lowercase();
        if seen.insert(key) {
            names.push(c.provider_name.clone());
        }
    }
    (creds.len(), format_provider_names_label(&names))
}

/// Detect host environment variables referenced by a provider catalog.
pub fn detected_env_vars_from_catalog(catalog: &[ProviderCatalogEntry]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in catalog {
        for var in &entry.env_vars {
            if seen.insert(var.clone()) && crate::tools::host_env_var(var).is_some() {
                out.push(var.clone());
            }
        }
    }
    out
}

/// Mask an API key for display without leaking secret material.
pub fn mask_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "****".into();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// Validate a provider/credential/method identifier passed as a CLI positional argument.
/// Strictly allows safe ASCII identifier characters so Windows `cmd /c` wrappers cannot interpret metacharacters.
pub fn validate_cli_token(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    let valid_char = |c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/' | '@')
    };
    if s.is_empty() || s.len() > 128 || s.starts_with('-') || !s.chars().all(valid_char) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.invalidProviderParam",
            format!("Invalid {field}"),
        )
        .param("field", field));
    }
    Ok(s.to_string())
}

/// Validate an optional form answer value (such as a GitHub Enterprise domain or GitLab URL).
/// Rejects whitespace, leading `-`, control characters, and Windows `cmd.exe` metacharacters.
pub fn validate_provider_answer_value(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    let valid_char =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/');
    if s.len() > 256 || s.starts_with('-') || !s.chars().all(valid_char) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.invalidProviderParam",
            format!("Invalid {field}"),
        )
        .param("field", field));
    }
    Ok(s.to_string())
}

pub fn strip_ansi_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// Run a short-lived provider-auth CLI subcommand with bounded timeout and concurrent pipe pumping.
pub fn run_provider_cli(
    program_label: &str,
    program: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> Result<String> {
    let args_owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let mut cmd = crate::adapters::std_command(program, &args_owned);
    crate::proctree::prepare_std(&mut cmd);
    cmd.stdin(if stdin_data.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| {
        AppError::i18n(
            "process.spawnFailed",
            format!("Failed to start {program_label}: {e}"),
        )
        .param("program", program_label)
        .param("cause", e.to_string())
    })?;
    let tree = crate::proctree::Tree::attach_std(&child);

    let stdin_handle = match (stdin_data, child.stdin.take()) {
        (Some(bytes), Some(mut sin)) => {
            let owned = bytes.to_vec();
            Some(std::thread::spawn(move || {
                let _ = sin.write_all(&owned);
            }))
        }
        _ => None,
    };
    let stdout_handle = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None if Instant::now() >= deadline => {
                tree.kill();
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                let msg = format!("Timed out waiting for {program_label} auth command");
                bail!(AppError::i18n("account.providerCliFailed", msg.clone()).param("cause", msg));
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
    if !status.success() {
        let fallback = format!("{program_label} auth command failed");
        let msg = strip_ansi_simple(&stderr)
            .lines()
            .rev()
            .chain(strip_ansi_simple(&stdout).lines().rev())
            .map(str::trim)
            .find(|l| !l.is_empty() && !matches!(*l, "│" | "└" | "┌" | "└  Failed"))
            .unwrap_or(&fallback)
            .trim_start_matches(['■', '◇', '●', '│', ' '])
            .to_string();
        bail!(AppError::i18n("account.providerCliFailed", msg.clone()).param("cause", msg));
    }
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_auth_core_contains_zero_concrete_agent_branches() {
        let full = include_str!("provider_auth.rs").replace("\r\n", "\n");
        let (prod, _) = full
            .split_once("\n#[cfg(test)]\nmod tests")
            .expect("provider_auth.rs has #[cfg(test)] mod tests");
        assert!(
            prod.lines().count() > 250,
            "provider_auth.rs guard must cover full production code"
        );
        crate::agents::arch_guards::assert_zero_concrete_agents(
            "provider_auth.rs",
            prod,
            &[
                "ToolKind",
                "agent_ids::",
                "pi_catalog",
                "pi_auth",
                "read_pi_",
                "PI_AUTH_LOCK",
            ],
            &[],
        );
    }

    #[test]
    fn masks_api_keys_safely() {
        assert_eq!(mask_key("short"), "****");
        assert_eq!(mask_key("12345678"), "****");
        assert_eq!(mask_key("sk-proj-abcdef123456"), "sk-p…3456");
    }

    #[test]
    fn validates_cli_tokens_against_flag_and_shell_injection() {
        assert_eq!(validate_cli_token("openai", "providerId").unwrap(), "openai");
        assert_eq!(
            validate_cli_token("github-copilot", "providerId").unwrap(),
            "github-copilot"
        );
        assert_eq!(
            validate_cli_token("org.acme/model:v1@us", "providerId").unwrap(),
            "org.acme/model:v1@us"
        );
        for bad in [
            "",
            "--standalone",
            "foo bar",
            "foo\nbar",
            "openai&calc",
            "a|b",
            "a>out",
            "a<in",
            "a^b",
            "%PATH%",
            "cred\"1",
            "a!b",
            "a(b)",
            "a;b",
            "a`id`",
            "a$b",
            "a\\b",
        ] {
            assert!(validate_cli_token(bad, "providerId").is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn validates_provider_answer_values() {
        assert_eq!(validate_provider_answer_value("", "enterpriseUrl").unwrap(), "");
        assert_eq!(
            validate_provider_answer_value("company.ghe.com", "enterpriseUrl").unwrap(),
            "company.ghe.com"
        );
        assert_eq!(
            validate_provider_answer_value("https://gitlab.corp.internal:8443", "instanceUrl")
                .unwrap(),
            "https://gitlab.corp.internal:8443"
        );
        for bad in ["-evil", "a&calc", "a|b", "a b", "a\"b", "a%PATH%", "a\nb"] {
            assert!(
                validate_provider_answer_value(bad, "enterpriseUrl").is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }
}
