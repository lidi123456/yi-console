//! Zero-cloud-dependency GitHub (`gh`) and GitLab (`glab`) forge gateway:
//! PR/MR status, template discovery, creation, CI check runs, failed job logs, and review comments.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use yi_proto::{error_codes, AppError};

const FORGE_TIMEOUT_SECS: u64 = 20;
const LOG_MAX_BYTES: usize = 24 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeKind {
    Github,
    Gitlab,
}

impl ForgeKind {
    #[allow(dead_code)]
    pub fn as_str(&self) -> &'static str {
        match self {
            ForgeKind::Github => "github",
            ForgeKind::Gitlab => "gitlab",
        }
    }
}

pub fn detect_forge_from_url(url: &str) -> Option<ForgeKind> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.contains("gitlab") {
        Some(ForgeKind::Gitlab)
    } else if lower.contains("github") {
        Some(ForgeKind::Github)
    } else {
        None
    }
}

const PIPE_READ_CAP_BYTES: usize = 2 * 1024 * 1024;
const PIPE_DRAIN_GRACE_MS: u64 = 300;

struct PipeCapture {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl PipeCapture {
    fn collect_bounded(self) -> Vec<u8> {
        let _ = self.done.recv_timeout(std::time::Duration::from_millis(PIPE_DRAIN_GRACE_MS));
        self.buf.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

/// Drain an OS pipe concurrently up to `cap` retained bytes (discarding any overflow while still
/// draining until EOF so the child process can never deadlock on a full pipe buffer).
/// Uses a detached reader + bounded EOF wait so a detached grandchild holding the pipe write FD
/// can never hang the caller.
fn spawn_bounded_pipe_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> PipeCapture {
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let out_bg = out.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut g) = out_bg.lock() {
                        if g.len() < cap {
                            let keep = (cap - g.len()).min(n);
                            g.extend_from_slice(&buf[..keep]);
                        }
                    }
                }
            }
        }
        let _ = tx.send(());
    });
    PipeCapture { buf: out, done: rx }
}

fn run_cli(cwd: &Path, program: &str, args: &[&str]) -> Result<std::process::Output> {
    let resolved = crate::tools::which(program).unwrap_or_else(|| PathBuf::from(program));
    let mut cmd = std::process::Command::new(resolved);
    crate::tools::apply_effective_env(&mut cmd);
    cmd.args(args)
        .current_dir(cwd)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GLAB_NO_PROMPT", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    crate::proctree::prepare_std(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "forge.cliNotFound",
            format!("Required CLI `{program}` is not installed or not on PATH: {e}"),
        )
        .param("cli", program)
    })?;
    let tree = crate::proctree::Tree::attach_std(&child);
    let stdout_cap = child.stdout.take().map(|r| spawn_bounded_pipe_reader(r, PIPE_READ_CAP_BYTES));
    let stderr_cap = child.stderr.take().map(|r| spawn_bounded_pipe_reader(r, PIPE_READ_CAP_BYTES));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(FORGE_TIMEOUT_SECS);
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            tree.kill();
            let _ = child.kill();
            let _ = child.wait();
            drop(tree);
            return Err(AppError::timeout("forge.timeout", format!("`{program}` timed out")).into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // Drop the process tree handle so any non-detached descendants holding the pipes terminate cleanly
    drop(tree);
    let stdout = stdout_cap.map(PipeCapture::collect_bounded).unwrap_or_default();
    let stderr = stderr_cap.map(PipeCapture::collect_bounded).unwrap_or_default();
    Ok(std::process::Output { status, stdout, stderr })
}

fn forge_cli_err(program: &str, stderr: &[u8]) -> anyhow::Error {
    let cause = String::from_utf8_lossy(stderr).trim().to_string();
    let msg = if cause.is_empty() {
        format!("`{program}` command failed")
    } else {
        format!("`{program}` failed: {cause}")
    };
    AppError::coded(error_codes::INTERNAL, "forge.cliFailed", msg)
        .param("cli", program)
        .param("cause", cause)
        .into()
}

fn remote_url(root: &Path) -> Option<String> {
    for remote in ["origin", "upstream"] {
        let mut cmd = std::process::Command::new("git");
        cmd.args(["remote", "get-url", remote])
            .current_dir(root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn resolve_repo_and_forge(cwd: &str) -> Result<(std::path::PathBuf, ForgeKind, String)> {
    let dir = crate::paths::expand(cwd);
    let Some(root) = crate::gitops::repo_root(&dir) else {
        return Err(AppError::coded(error_codes::NOT_FOUND, "git.notRepo", "Not a Git repository").into());
    };
    let url = remote_url(&root).unwrap_or_default();
    let forge = detect_forge_from_url(&url).unwrap_or(ForgeKind::Github);
    Ok((root, forge, url))
}

fn extract_gh_run_id(link: &str) -> Option<String> {
    let marker = "/actions/runs/";
    let idx = link.find(marker)?;
    let rest = &link[idx + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then_some(digits)
}

/// RPC `git.forgeStatus`: detect forge CLI availability, auth state, and open PR/MR summary for current branch.
pub fn forge_status(cwd: &str) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let Some(root) = crate::gitops::repo_root(&dir) else {
        return Ok(json!({ "available": false, "authenticated": false }));
    };
    let branch = crate::gitops::current_branch(&root);
    let url = remote_url(&root);
    let Some(forge) = url.as_deref().and_then(detect_forge_from_url) else {
        return Ok(json!({
            "available": false,
            "authenticated": false,
            "remoteUrl": url,
            "branch": branch,
        }));
    };

    match forge {
        ForgeKind::Github => {
            let auth = match run_cli(&root, "gh", &["auth", "status"]) {
                Ok(o) => o.status.success(),
                Err(_) => {
                    return Ok(json!({
                        "provider": "github",
                        "available": false,
                        "authenticated": false,
                        "remoteUrl": url,
                        "branch": branch,
                    }));
                }
            };
            if !auth {
                return Ok(json!({
                    "provider": "github",
                    "available": true,
                    "authenticated": false,
                    "remoteUrl": url,
                    "branch": branch,
                }));
            }
            let pr_out = run_cli(
                &root,
                "gh",
                &[
                    "pr",
                    "view",
                    "--json",
                    "number,title,url,state,isDraft,headRefName,baseRefName,reviewDecision,statusCheckRollup",
                ],
            );
            let pr = pr_out.ok().and_then(|o| {
                if !o.status.success() {
                    return None;
                }
                let v: Value = serde_json::from_slice(&o.stdout).ok()?;
                let mut total = 0u32;
                let mut passed = 0u32;
                let mut failed = 0u32;
                let mut pending = 0u32;
                if let Some(arr) = v["statusCheckRollup"].as_array() {
                    for c in arr {
                        total += 1;
                        let concl = c["conclusion"]
                            .as_str()
                            .or_else(|| c["state"].as_str())
                            .unwrap_or("")
                            .to_ascii_uppercase();
                        let status = c["status"].as_str().unwrap_or("").to_ascii_uppercase();
                        if matches!(concl.as_str(), "SUCCESS" | "SKIPPED" | "NEUTRAL") {
                            passed += 1;
                        } else if matches!(
                            concl.as_str(),
                            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
                        ) {
                            failed += 1;
                        } else if status != "COMPLETED" || matches!(concl.as_str(), "" | "PENDING" | "IN_PROGRESS" | "QUEUED") {
                            pending += 1;
                        }
                    }
                }
                Some(json!({
                    "number": v["number"],
                    "title": v["title"],
                    "url": v["url"],
                    "state": v["state"],
                    "isDraft": v["isDraft"].as_bool().unwrap_or(false),
                    "headBranch": v["headRefName"],
                    "baseBranch": v["baseRefName"],
                    "reviewDecision": v["reviewDecision"],
                    "checksSummary": {
                        "total": total,
                        "passed": passed,
                        "failed": failed,
                        "pending": pending,
                    },
                }))
            });
            Ok(json!({
                "provider": "github",
                "forge": "github",
                "cli": "gh",
                "available": true,
                "authenticated": true,
                "remoteUrl": url,
                "branch": branch,
                "pr": pr,
            }))
        }
        ForgeKind::Gitlab => {
            let auth = match run_cli(&root, "glab", &["auth", "status"]) {
                Ok(o) => o.status.success(),
                Err(_) => {
                    return Ok(json!({
                        "provider": "gitlab",
                        "available": false,
                        "authenticated": false,
                        "remoteUrl": url,
                        "branch": branch,
                    }));
                }
            };
            if !auth {
                return Ok(json!({
                    "provider": "gitlab",
                    "available": true,
                    "authenticated": false,
                    "remoteUrl": url,
                    "branch": branch,
                }));
            }
            let mr_out = run_cli(&root, "glab", &["mr", "view", "-F", "json"]);
            let pr = mr_out.ok().and_then(|o| {
                if !o.status.success() {
                    return None;
                }
                let v: Value = serde_json::from_slice(&o.stdout).ok()?;
                let p_status = v["head_pipeline"]["status"].as_str().unwrap_or("");
                let (total, passed, failed, pending) = match p_status {
                    "success" => (1, 1, 0, 0),
                    "failed" | "canceled" => (1, 0, 1, 0),
                    "running" | "pending" | "created" => (1, 0, 0, 1),
                    _ => (0, 0, 0, 0),
                };
                Some(json!({
                    "number": v["iid"],
                    "title": v["title"],
                    "url": v["web_url"],
                    "state": v["state"],
                    "isDraft": v["draft"].as_bool().or_else(|| v["work_in_progress"].as_bool()).unwrap_or(false),
                    "headBranch": v["source_branch"],
                    "baseBranch": v["target_branch"],
                    "checksSummary": {
                        "total": total,
                        "passed": passed,
                        "failed": failed,
                        "pending": pending,
                    },
                }))
            });
            Ok(json!({
                "provider": "gitlab",
                "forge": "gitlab",
                "cli": "glab",
                "available": true,
                "authenticated": true,
                "remoteUrl": url,
                "branch": branch,
                "pr": pr,
            }))
        }
    }
}

/// RPC `git.prTemplate`: read repo PR/MR template if present.
pub fn pr_template(cwd: &str) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let Some(root) = crate::gitops::repo_root(&dir) else {
        return Ok(json!({ "path": Value::Null, "content": "", "template": "" }));
    };
    let Ok(root_canon) = root.canonicalize() else {
        return Ok(json!({ "path": Value::Null, "content": "", "template": "" }));
    };
    for rel in [
        ".github/pull_request_template.md",
        ".github/PULL_REQUEST_TEMPLATE.md",
        "docs/pull_request_template.md",
        "PULL_REQUEST_TEMPLATE.md",
        ".gitlab/merge_request_templates/Default.md",
    ] {
        let p = root.join(rel);
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 64 * 1024 {
                if p.canonicalize().is_ok_and(|c| c.starts_with(&root_canon)) {
                    if let Ok(content) = std::fs::read_to_string(&p) {
                        return Ok(json!({ "path": rel, "content": content, "template": content }));
                    }
                }
            }
        }
    }
    Ok(json!({ "path": Value::Null, "content": "", "template": "" }))
}

/// RPC `git.prCreate`: create a PR/MR via `gh` or `glab`.
pub fn pr_create(cwd: &str, title: &str, body: &str, base: Option<&str>, draft: bool) -> Result<Value> {
    let title = title.trim();
    if title.is_empty() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "forge.prTitleEmpty",
            "PR title cannot be empty",
        )
        .into());
    }
    let (root, forge, _) = resolve_repo_and_forge(cwd)?;
    match forge {
        ForgeKind::Github => {
            let mut args = vec!["pr", "create", "--title", title, "--body", body];
            if let Some(b) = base.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--base");
                args.push(b);
            }
            if draft {
                args.push("--draft");
            }
            let out = run_cli(&root, "gh", &args)?;
            if !out.status.success() {
                return Err(forge_cli_err("gh", &out.stderr));
            }
            let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let number = url
                .rsplit('/')
                .next()
                .and_then(|s| s.parse::<u64>().ok());
            Ok(json!({ "provider": "github", "number": number, "url": url, "title": title }))
        }
        ForgeKind::Gitlab => {
            let mut args = vec!["mr", "create", "--title", title, "--description", body, "--yes"];
            if let Some(b) = base.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--target-branch");
                args.push(b);
            }
            if draft {
                args.push("--draft");
            }
            let out = run_cli(&root, "glab", &args)?;
            if !out.status.success() {
                return Err(forge_cli_err("glab", &out.stderr));
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let url = stdout
                .split_whitespace()
                .find(|w| w.starts_with("http://") || w.starts_with("https://"))
                .unwrap_or("")
                .to_string();
            let number = url
                .rsplit('/')
                .next()
                .and_then(|s| s.parse::<u64>().ok());
            Ok(json!({ "provider": "gitlab", "number": number, "url": url, "title": title }))
        }
    }
}

/// RPC `git.prChecks`: list CI checks for the current branch's PR/MR.
pub fn pr_checks(cwd: &str, number: Option<u64>) -> Result<Value> {
    let (root, forge, _) = resolve_repo_and_forge(cwd)?;
    match forge {
        ForgeKind::Github => {
            let num_s = number.map(|n| n.to_string());
            let mut args = vec!["pr", "checks"];
            if let Some(ref ns) = num_s {
                args.push(ns.as_str());
            }
            args.extend(["--json", "name,state,bucket,link,workflow,description"]);
            let out = run_cli(&root, "gh", &args)?;
            if !out.status.success() && out.stdout.is_empty() {
                return Err(forge_cli_err("gh", &out.stderr));
            }
            let raw: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_default();
            let checks: Vec<Value> = raw
                .into_iter()
                .map(|c| {
                    let link = c["link"].as_str().unwrap_or("");
                    let run_id = extract_gh_run_id(link);
                    json!({
                        "name": c["name"],
                        "workflow": c["workflow"],
                        "state": c["state"],
                        "bucket": c["bucket"],
                        "url": link,
                        "link": link,
                        "runId": run_id,
                        "summary": c["description"],
                        "description": c["description"],
                    })
                })
                .collect();
            Ok(json!({ "provider": "github", "checks": checks }))
        }
        ForgeKind::Gitlab => {
            let out = run_cli(&root, "glab", &["ci", "status", "--compact"])?;
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let checks = if text.is_empty() {
                vec![]
            } else {
                text.lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| {
                        let lower = l.to_ascii_lowercase();
                        let bucket = if lower.contains("failed") {
                            "fail"
                        } else if lower.contains("passed") || lower.contains("success") {
                            "pass"
                        } else {
                            "pending"
                        };
                        json!({ "name": l.trim(), "bucket": bucket, "state": bucket })
                    })
                    .collect()
            };
            Ok(json!({ "provider": "gitlab", "checks": checks }))
        }
    }
}

/// RPC `git.prCheckLog`: fetch failed CI log snippet for feeding into AI.
pub fn pr_check_log(cwd: &str, run_id: Option<&str>, _check_name: Option<&str>) -> Result<Value> {
    let (root, forge, _) = resolve_repo_and_forge(cwd)?;
    match forge {
        ForgeKind::Github => {
            let Some(rid) = run_id.map(str::trim).filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())) else {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "forge.invalidRunId",
                    "Numeric GitHub Actions runId is required",
                )
                .into());
            };
            let out = run_cli(&root, "gh", &["run", "view", rid, "--log-failed"])?;
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            if text.trim().is_empty() && !out.status.success() {
                return Err(forge_cli_err("gh", &out.stderr));
            }
            let mut truncated = false;
            if text.len() > LOG_MAX_BYTES {
                let mut start = text.len() - LOG_MAX_BYTES;
                while !text.is_char_boundary(start) {
                    start += 1;
                }
                text = text[start..].to_string();
                truncated = true;
            }
            Ok(json!({ "text": text, "log": text, "truncated": truncated }))
        }
        ForgeKind::Gitlab => {
            let out = run_cli(&root, "glab", &["ci", "trace"])?;
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            let mut truncated = false;
            if text.len() > LOG_MAX_BYTES {
                let mut start = text.len() - LOG_MAX_BYTES;
                while !text.is_char_boundary(start) {
                    start += 1;
                }
                text = text[start..].to_string();
                truncated = true;
            }
            Ok(json!({ "text": text, "log": text, "truncated": truncated }))
        }
    }
}

/// RPC `git.prComments`: list review & conversation comments on the branch's PR/MR.
pub fn pr_comments(cwd: &str, number: Option<u64>) -> Result<Value> {
    let (root, forge, _) = resolve_repo_and_forge(cwd)?;
    match forge {
        ForgeKind::Github => {
            let num_s = number.map(|n| n.to_string());
            let mut args = vec!["pr", "view"];
            if let Some(ref ns) = num_s {
                args.push(ns.as_str());
            }
            args.extend(["--json", "number,comments,reviews"]);
            let out = run_cli(&root, "gh", &args)?;
            if !out.status.success() {
                return Err(forge_cli_err("gh", &out.stderr));
            }
            let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
            let mut comments: Vec<Value> = Vec::new();
            if let Some(arr) = v["comments"].as_array() {
                for c in arr {
                    comments.push(json!({
                        "id": c["id"],
                        "author": c["author"]["login"].as_str().unwrap_or("unknown"),
                        "body": c["body"].as_str().unwrap_or(""),
                        "createdAt": c["createdAt"].as_str().unwrap_or(""),
                        "url": c["url"].as_str().unwrap_or(""),
                    }));
                }
            }
            if let Some(arr) = v["reviews"].as_array() {
                for r in arr {
                    let body = r["body"].as_str().unwrap_or("").trim();
                    if body.is_empty() {
                        continue;
                    }
                    comments.push(json!({
                        "id": r["id"],
                        "author": r["author"]["login"].as_str().unwrap_or("unknown"),
                        "body": body,
                        "state": r["state"].as_str().unwrap_or(""),
                        "createdAt": r["submittedAt"].as_str().unwrap_or(""),
                    }));
                }
            }
            // Also fetch inline diff review comments if PR number is available
            if let Some(pr_num) = v["number"].as_u64() {
                if let Ok(api_out) = run_cli(
                    &root,
                    "gh",
                    &["api", &format!("repos/{{owner}}/{{repo}}/pulls/{pr_num}/comments")],
                ) {
                    if api_out.status.success() {
                        if let Ok(arr) = serde_json::from_slice::<Vec<Value>>(&api_out.stdout) {
                            for c in arr {
                                comments.push(json!({
                                    "id": c["id"].to_string(),
                                    "author": c["user"]["login"].as_str().unwrap_or("unknown"),
                                    "body": c["body"].as_str().unwrap_or(""),
                                    "path": c["path"].as_str(),
                                    "line": c["line"].as_u64().or_else(|| c["original_line"].as_u64()),
                                    "createdAt": c["created_at"].as_str().unwrap_or(""),
                                    "url": c["html_url"].as_str().unwrap_or(""),
                                }));
                            }
                        }
                    }
                }
            }
            Ok(json!({ "provider": "github", "comments": comments }))
        }
        ForgeKind::Gitlab => {
            let out = run_cli(&root, "glab", &["mr", "view", "--comments", "-F", "json"])?;
            if !out.status.success() {
                return Err(forge_cli_err("glab", &out.stderr));
            }
            let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
            let mut comments = Vec::new();
            if let Some(arr) = v["Notes"].as_array().or_else(|| v["notes"].as_array()) {
                for n in arr {
                    if n["system"].as_bool().unwrap_or(false) {
                        continue;
                    }
                    comments.push(json!({
                        "id": n["id"].to_string(),
                        "author": n["author"]["username"].as_str().unwrap_or("unknown"),
                        "body": n["body"].as_str().unwrap_or(""),
                        "path": n["position"]["new_path"].as_str(),
                        "line": n["position"]["new_line"].as_u64(),
                        "createdAt": n["created_at"].as_str().unwrap_or(""),
                    }));
                }
            }
            Ok(json!({ "provider": "gitlab", "comments": comments }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_github_and_gitlab_remotes() {
        assert_eq!(detect_forge_from_url("git@github.com:org/repo.git"), Some(ForgeKind::Github));
        assert_eq!(detect_forge_from_url("https://github.enterprise.internal/org/repo"), Some(ForgeKind::Github));
        assert_eq!(detect_forge_from_url("git@gitlab.com:group/proj.git"), Some(ForgeKind::Gitlab));
        assert_eq!(detect_forge_from_url("https://gitlab.company.io/a/b"), Some(ForgeKind::Gitlab));
        assert_eq!(detect_forge_from_url("https://example.com/repo.git"), None);
    }

    #[test]
    fn extracts_run_id_from_actions_link() {
        assert_eq!(
            extract_gh_run_id("https://github.com/org/repo/actions/runs/987654321/job/111222"),
            Some("987654321".into())
        );
        assert_eq!(extract_gh_run_id("https://example.com/status"), None);
    }
}
