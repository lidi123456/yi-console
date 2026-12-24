//! Amp CLI model (`amp models --json`) and quota (`amp usage --details`) probes.
//!
//! IMPORTANT: Every Amp CLI invocation uses `Stdio::null()` on stdin because unauthenticated
//! Amp commands otherwise print `Would you like to log in to Amp? [(y)es, (n)o]:` and block.

use crate::agents::common::non_empty_str;
use crate::probe::{tool_not_found_err, Probe, ProbeEnv, QuotaInfo, QuotaWindow};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use yi_proto::*;

async fn run_amp_cli(
    program: &Path,
    penv: &ProbeEnv,
    args: &[&str],
    timeout: Duration,
) -> Result<(bool, String, String)> {
    let args_vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut cmd: tokio::process::Command = crate::adapters::std_command(program, &args_vec).into();
    crate::proctree::prepare(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for k in &penv.env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in &penv.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let child = crate::proctree::spawn(cmd)?;
    let _tree = crate::proctree::Tree::attach(&child);
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            AppError::timeout("quota.probeTimeout", "Timed out querying amp")
                .param("tool", super::ID)
                .param("agent", super::ID)
        })??;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    ))
}

/// Detect unauthenticated responses without matching bare `"401"` inside normal successful
/// usage output (e.g. balance `$401.20` or username `user401@example.com`).
fn looks_unauthenticated(text: &str, ok: bool) -> bool {
    let low = text.to_ascii_lowercase();
    if low.contains("would you like to log in")
        || low.contains("not logged in")
        || low.contains("run `amp login`")
    {
        return true;
    }
    if !ok {
        return low.contains("unauthorized")
            || low.contains("invalid api key")
            || low.contains("http 401")
            || low.contains("status 401")
            || low.contains("401 unauthorized");
    }
    false
}

pub(crate) fn parse_amp_models_json(raw: &str) -> Vec<ModelOption> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return vec![];
    };
    let arr = val
        .as_array()
        .or_else(|| val["models"].as_array())
        .or_else(|| val["data"].as_array());
    let Some(items) = arr else {
        return vec![];
    };
    let mut out = Vec::new();
    for item in items {
        if item["available"].as_bool() == Some(false) {
            continue;
        }
        let Some(id) = non_empty_str(&item["id"])
            .or_else(|| non_empty_str(&item["model"]))
            .or_else(|| non_empty_str(&item["slug"]))
        else {
            continue;
        };
        let name = non_empty_str(&item["displayName"])
            .or_else(|| non_empty_str(&item["name"]))
            .unwrap_or(id)
            .to_string();
        let description = non_empty_str(&item["description"])
            .or_else(|| non_empty_str(&item["summary"]))
            .unwrap_or("")
            .to_string();
        let efforts: Vec<String> = item["efforts"]
            .as_array()
            .or_else(|| item["reasoningEfforts"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|e| {
                e.as_str()
                    .or_else(|| e["id"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect();
        let default_effort = non_empty_str(&item["defaultEffort"])
            .or_else(|| non_empty_str(&item["default_effort"]))
            .unwrap_or("")
            .to_string();
        out.push(ModelOption {
            id: id.to_string(),
            name,
            description,
            resolved: String::new(),
            efforts,
            default_effort,
        });
    }
    out
}

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;
    let (ok, stdout, stderr) =
        run_amp_cli(&program, penv, &["models", "--json"], Duration::from_secs(12)).await?;
    let combined = format!("{stdout}\n{stderr}");
    if !ok {
        if looks_unauthenticated(&combined, false) {
            bail!(AppError::unauthorized(
                "account.ampNotLoggedIn",
                "Amp is not signed in. Run `amp login` or set AMP_API_KEY first.",
            ));
        }
        let detail = stderr.trim();
        let cause = if !detail.is_empty() {
            detail
        } else {
            stdout.trim()
        };
        bail!(AppError::i18n(
            "quota.usageReadFailed",
            format!("Failed to load Amp models: {cause}"),
        )
        .param("cause", cause));
    }
    let models = parse_amp_models_json(&stdout);
    Ok(Probe {
        models,
        ..Default::default()
    })
}

fn parse_dollar_pair(line: &str) -> Option<(f64, f64)> {
    // Matches patterns like "$4.20 / $10.00" or "$1,234.50 of $2,000.00"
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"\$([0-9]{1,3}(?:,[0-9]{3})+(?:\.[0-9]+)?|[0-9]+(?:\.[0-9]+)?)\s*(?:/|of)\s*\$([0-9]{1,3}(?:,[0-9]{3})+(?:\.[0-9]+)?|[0-9]+(?:\.[0-9]+)?)",
        )
        .expect("valid amp dollar pair regex")
    });
    let caps = re.captures(line)?;
    let a = caps.get(1)?.as_str().replace(',', "").parse::<f64>().ok()?;
    let b = caps.get(2)?.as_str().replace(',', "").parse::<f64>().ok()?;
    Some((a, b))
}

fn parse_single_dollar(line: &str) -> Option<f64> {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"\$([0-9]{1,3}(?:,[0-9]{3})+(?:\.[0-9]+)?|[0-9]+(?:\.[0-9]+)?)")
            .expect("valid amp single dollar regex")
    });
    re.captures(line)?
        .get(1)?
        .as_str()
        .replace(',', "")
        .parse::<f64>()
        .ok()
}

pub(crate) fn parse_amp_usage_output(
    ok: bool,
    stdout: &str,
    stderr: &str,
    penv: &ProbeEnv,
) -> Result<Value> {
    let combined = format!("{stdout}\n{stderr}");
    if looks_unauthenticated(&combined, ok) {
        bail!(AppError::unauthorized(
            "account.ampNotLoggedIn",
            "Amp is not signed in. Run `amp login` or set AMP_API_KEY first.",
        ));
    }
    if !ok {
        let detail = stderr.trim();
        let cause = if !detail.is_empty() {
            detail
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "amp usage exited with non-zero status"
        };
        bail!(AppError::i18n(
            "quota.usageReadFailed",
            format!("Failed to read Amp usage: {cause}"),
        )
        .param("cause", cause));
    }

    let mut windows = Vec::new();
    let mut email = penv.identity.email.clone();
    let mut plan = penv.identity.plan.clone();
    let mut summary_lines = Vec::new();

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let l = line.to_ascii_lowercase();
        if l.starts_with("signed in as") {
            if email.is_none() {
                let rest = line["signed in as".len()..]
                    .trim_start_matches(':')
                    .trim();
                if !rest.is_empty() {
                    email = Some(rest.to_string());
                }
            }
            continue;
        }
        if l.starts_with("account:") || l.starts_with("user:") {
            if email.is_none() {
                if let Some((_, rest)) = line.split_once(':') {
                    let v = rest.trim();
                    if !v.is_empty() {
                        email = Some(v.to_string());
                    }
                }
            }
            continue;
        }
        if l.starts_with("plan:") || l.starts_with("workspace:") {
            if let Some((_, rest)) = line.split_once(':') {
                let v = rest.trim();
                if !v.is_empty() && plan.is_none() {
                    plan = Some(v.to_string());
                }
            }
            continue;
        }
        if l.contains("free") && l.contains('$') {
            if let Some((rem, cap)) = parse_dollar_pair(line) {
                let pct = if cap > 0.0 {
                    let used = if l.contains("remain") || l.contains("left") {
                        (cap - rem).max(0.0)
                    } else {
                        rem
                    };
                    json!(((used / cap) * 100.0).clamp(0.0, 100.0).round() as u64)
                } else {
                    Value::Null
                };
                windows.push(QuotaWindow {
                    label: "Amp Free".into(),
                    label_key: Some("quota.ampFree".into()),
                    label_params: None,
                    used_percent: pct,
                    resets_at: Value::Null,
                    detail: Some(line.to_string()),
                    detail_i18n: None,
                });
                continue;
            }
        }
        if (l.contains("credit") || l.contains("balance") || l.contains("spend")) && l.contains('$')
        {
            let detail = if let Some(amt) = parse_single_dollar(line) {
                if l.contains("balance") || l.contains("remaining") || l.contains("credits") {
                    format!("${amt:.2}")
                } else {
                    line.to_string()
                }
            } else {
                line.to_string()
            };
            windows.push(QuotaWindow {
                label: "Balance".into(),
                label_key: Some("quota.balance".into()),
                label_params: None,
                used_percent: Value::Null,
                resets_at: Value::Null,
                detail: Some(detail),
                detail_i18n: None,
            });
            continue;
        }
        if summary_lines.len() < 3 {
            summary_lines.push(line.to_string());
        }
    }

    let (note, note_detail) = if windows.is_empty() {
        if !summary_lines.is_empty() {
            (Some(summary_lines.join(" · ")), None)
        } else {
            (
                Some("No Amp usage details reported for this account".into()),
                Some(ErrorDetail::new("quota.noQuotaInfo")),
            )
        }
    } else {
        (None, None)
    };

    Ok(QuotaInfo {
        account: json!({
            "email": email,
            "plan": plan,
        }),
        windows,
        note,
        note_detail,
    }
    .to_value())
}

pub(crate) async fn probe_quota(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Value> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;
    let (ok, stdout, stderr) =
        run_amp_cli(&program, penv, &["usage", "--details"], Duration::from_secs(15)).await?;
    parse_amp_usage_output(ok, &stdout, &stderr, penv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_amp_models_filters_unavailable_and_handles_usage_errors() {
        let raw_models = r#"[
            {"id":"openai/gpt-5.4","name":"GPT-5.4","summary":"Flagship summary","available":true,"efforts":["low","medium","high"],"defaultEffort":"medium"},
            {"id":"openai/deprecated","name":"Old","available":false}
        ]"#;
        let ms = parse_amp_models_json(raw_models);
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].id, "openai/gpt-5.4");
        assert_eq!(ms[0].description, "Flagship summary");
        assert_eq!(ms[0].efforts.len(), 3);

        // Case-insensitive "signed in as" prefix must extract email cleanly.
        let usage_text = "\
signed in as alice@example.com
Workspace: acme-eng
Amp Free: $7.50 / $10.00 remaining
Credits balance: $42.80
";
        let q = parse_amp_usage_output(true, usage_text, "", &ProbeEnv::default()).unwrap();
        assert_eq!(q["account"]["email"], "alice@example.com");
        assert_eq!(q["account"]["plan"], "acme-eng");
        let ws = q["windows"].as_array().unwrap();
        assert_eq!(ws.len(), 2);
        assert_eq!(ws[0]["labelKey"], "quota.ampFree");
        assert_eq!(ws[0]["usedPercent"], 25);
        assert_eq!(ws[1]["labelKey"], "quota.balance");
        assert_eq!(ws[1]["detail"], "$42.80");

        let unauth = parse_amp_usage_output(
            false,
            "Would you like to log in to Amp? [(y)es, (n)o]:",
            "",
            &ProbeEnv::default(),
        );
        assert!(unauth.is_err());

        // Non-zero exit with server error must propagate Err instead of caching empty Ok.
        let srv_err = parse_amp_usage_output(false, "", "500 Internal Server Error", &ProbeEnv::default());
        assert!(srv_err.is_err());

        // Normal balance/username containing "401" with ok=true must NOT be misclassified as unauthenticated.
        let ok_401 = parse_amp_usage_output(
            true,
            "Signed in as user401@example.com\nCredits balance: $1,401.20\n",
            "",
            &ProbeEnv::default(),
        )
        .unwrap();
        assert_eq!(ok_401["account"]["email"], "user401@example.com");
        assert_eq!(ok_401["windows"][0]["detail"], "$1401.20");

        // Four-digit and larger amounts WITHOUT commas must not be truncated by the comma branch.
        assert_eq!(parse_single_dollar("Credits balance: $1401.20"), Some(1401.20));
        assert_eq!(parse_single_dollar("Credits balance: $1,401.20"), Some(1401.20));
        assert_eq!(parse_single_dollar("Credits balance: $1,234,567.89"), Some(1234567.89));
        assert_eq!(parse_single_dollar("Credits balance: $12.34"), Some(12.34));
        assert_eq!(
            parse_dollar_pair("Amp Free: $1000.50 / $2000.00 remaining"),
            Some((1000.50, 2000.00))
        );
        assert_eq!(
            parse_dollar_pair("Amp Free: $1,234.50 of $2,000.00 remaining"),
            Some((1234.50, 2000.00))
        );
    }
}
