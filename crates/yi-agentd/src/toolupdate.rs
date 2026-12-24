//! Tool versions and upgrades for the tool list in the host manager.
//!
//! Upgrades run the tool's own update command (`claude update`, `codex update`, …), so each tool picks the right way for
//! how it was installed (npm, its install script, a package manager); we never install a copy of our own. The newest
//! published version is only known for tools on npm; the others show an upgrade button without a version to compare.

use crate::hub::Hub;
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use yi_proto::{error_codes, methods, AgentId, AppError, ErrorDetail};

/// An update command still running after this long is ended
const MAX_RUN: Duration = Duration::from_secs(600);
/// Lines of output kept per job (for a client that opens the list while it runs)
const KEEP_LINES: usize = 200;
/// How long a latest-version lookup is reused
const LATEST_TTL_MS: i64 = 10 * 60_000;

fn jobs() -> &'static Mutex<HashMap<AgentId, ToolJob>> {
    static J: OnceLock<Mutex<HashMap<AgentId, ToolJob>>> = OnceLock::new();
    J.get_or_init(Default::default)
}

type Latest = (i64, Result<String, (String, ErrorDetail)>);
fn latest_cache() -> &'static Mutex<HashMap<AgentId, Latest>> {
    static C: OnceLock<Mutex<HashMap<AgentId, Latest>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolJob {
    pub running: bool,
    /// Set when finished: whether the update command succeeded
    pub ok: Option<bool>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<ErrorDetail>,
    /// Versions reported by `--version` before and after
    pub from: Option<String>,
    pub to: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub output: VecDeque<String>,
}

/// "npm" when the executable lives in (or links into) an npm global install, else "native"
fn install_via(path: &Path) -> &'static str {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = |p: &Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
    let (a, b) = (s(path), s(&real));
    // Windows npm shims: %APPDATA%\npm\tool.cmd
    if a.contains("/node_modules/") || b.contains("/node_modules/") || a.contains("/appdata/roaming/npm/") {
        "npm"
    } else {
        "native"
    }
}

fn npm_latest(pkg: &str) -> Result<String, (String, ErrorDetail)> {
    let reg = std::env::var("npm_config_registry")
        .or_else(|_| std::env::var("NPM_CONFIG_REGISTRY"))
        .unwrap_or_else(|_| "https://registry.npmjs.org".into());
    let url = format!("{}/{pkg}/latest", reg.trim_end_matches('/'));
    let map_err = |cause: String| {
        (
            format!("Failed to check latest version: {cause}"),
            ErrorDetail::new("toolUpdate.checkLatestFailed").param("cause", cause),
        )
    };
    let mut resp = ureq::get(&url)
        .header("Accept", "application/json")
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .call()
        .map_err(|e| map_err(e.to_string()))?;
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| map_err(e.to_string()))?;
    let v: Value = serde_json::from_str(&body).map_err(|e| map_err(e.to_string()))?;
    v["version"].as_str().map(str::to_string).ok_or_else(|| {
        (
            "Failed to check latest version: response is missing version field".into(),
            ErrorDetail::new("toolUpdate.checkLatestMissingVersion"),
        )
    })
}

/// `agents.latest` (and legacy `tools.latest`)
pub fn latest(hub: &Hub, refresh: bool) -> Value {
    let settings = hub.settings.read().unwrap().clone();
    let agents = hub.agents.detect(&settings, &hub.accounts, false);
    let now = crate::util::now_ms();
    // Look up npm-published agents in parallel; each is one small HTTPS request
    let lookups: Vec<_> = agents
        .iter()
        .filter(|a| a.available && a.capabilities.update.can_update)
        .filter_map(|a| {
            a.capabilities
                .update
                .npm_package
                .clone()
                .map(|pkg| (a.id.clone(), pkg))
        })
        .filter(|(id, _)| {
            refresh || latest_cache().lock().unwrap().get(id).map_or(true, |(at, _)| now - at > LATEST_TTL_MS)
        })
        .map(|(id, pkg)| (id, std::thread::spawn(move || npm_latest(&pkg))))
        .collect();
    for (id, h) in lookups {
        let r = h.join().unwrap_or_else(|_| {
            Err((
                "Failed to check latest version".into(),
                ErrorDetail::new("toolUpdate.checkLatestPanicked"),
            ))
        });
        latest_cache().lock().unwrap().insert(id, (now, r));
    }
    // Re-read current agent detection AFTER blocking npm lookups finish so any custom ACP
    // additions/removals or tool path changes saved while lookups ran are never rolled back.
    let settings = hub.settings.read().unwrap().clone();
    let agents = hub.agents.detect(&settings, &hub.accounts, false);
    let legacy_tools = hub.agents.legacy_tools(&settings, &hub.accounts, false);
    let cache = latest_cache().lock().unwrap();
    let mut out = serde_json::Map::new();
    for a in &agents {
        if !a.capabilities.update.can_update {
            continue;
        }
        let mut v = json!({ "canUpdate": a.available });
        if let Some(p) = &a.path {
            v["via"] = json!(install_via(Path::new(p)));
        }
        match cache.get(&a.id).filter(|_| a.available) {
            Some((_, Ok(l))) => v["latest"] = json!(l),
            Some((_, Err((e, d)))) => {
                v["error"] = json!(e);
                v["errorDetail"] = json!(d);
            }
            None => {}
        }
        out.insert(a.id.as_str().into(), v);
    }
    let jobs: serde_json::Map<String, Value> = jobs()
        .lock()
        .unwrap()
        .iter()
        .map(|(k, j)| (k.as_str().to_string(), serde_json::to_value(j).unwrap_or(Value::Null)))
        .collect();
    json!({
        "agents": out,
        "tools": out,
        "jobs": jobs,
        "agentsInfo": agents,
        "info": legacy_tools,
    })
}

/// `agents.update` (and legacy `tools.update`): checks, then runs the update in the background and returns at once
pub async fn start_agent(hub: &Arc<Hub>, agent_id: AgentId) -> Result<Value> {
    let settings = hub.settings.read().unwrap().clone();
    let agent = hub.agents.resolve(&agent_id, &settings).ok_or_else(|| {
        AppError::unsupported("toolUpdate.notUpgradable", "This agent cannot be upgraded")
    })?;
    let update = agent.capabilities(&settings).update;
    if !update.can_update || update.args.is_empty() {
        return Err(AppError::unsupported("toolUpdate.notUpgradable", "This agent cannot be upgraded").into());
    }
    let info = hub
        .agents
        .detect(&settings, &hub.accounts, false)
        .into_iter()
        .find(|a| a.id == agent_id);
    let Some(path) = info
        .as_ref()
        .and_then(|t| t.path.clone())
        .filter(|_| info.as_ref().is_some_and(|t| t.available))
    else {
        bail!(
            AppError::coded(
                error_codes::NOT_FOUND,
                "toolUpdate.notInstalled",
                format!("{} is not installed on this machine", agent_id.as_str()),
            )
            .param("tool", agent_id.as_str())
            .param("agent", agent_id.as_str())
        );
    };
    if jobs().lock().unwrap().values().any(|j| j.running) {
        bail!(AppError::busy(
            "toolUpdate.anotherRunning",
            "Another agent upgrade is in progress; try again after it finishes",
        ));
    }
    let (busy, released) = hub.agent_in_use(&agent_id, cfg!(windows));
    if busy > 0 {
        bail!(
            AppError::busy(
                "toolUpdate.sessionsInUse",
                format!(
                    "{busy} {} session(s) are currently in use; try again after they finish",
                    agent_id.as_str()
                ),
            )
            .param("count", busy)
            .param("tool", agent_id.as_str())
            .param("agent", agent_id.as_str())
        );
    }
    for _ in 0..50 {
        if released.iter().all(|tx| tx.is_closed()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    {
        let mut g = jobs().lock().unwrap();
        if g.values().any(|j| j.running) {
            bail!(AppError::busy(
                "toolUpdate.anotherRunning",
                "Another agent upgrade is in progress; try again after it finishes",
            ));
        }
        g.insert(
            agent_id.clone(),
            ToolJob {
                running: true,
                from: info.and_then(|t| t.version),
                started_at: crate::util::now_ms(),
                ..Default::default()
            },
        );
    }
    publish(hub, &agent_id, None, None, None);
    let hub2 = hub.clone();
    let args = update.args;
    tokio::spawn(async move {
        let (ok, error, error_detail) = match run(&hub2, &agent_id, Path::new(&path), &args).await {
            Ok(true) => (true, None, None),
            Ok(false) => (false, None, None),
            Err(e) => {
                let detail = e
                    .chain()
                    .find_map(|c| c.downcast_ref::<AppError>())
                    .and_then(|a| a.detail.clone());
                (false, Some(e.to_string()), detail)
            }
        };
        let hub3 = hub2.clone();
        // Re-detect: the update may have moved the executable or changed its version
        let (agents, tools) = tokio::task::spawn_blocking(move || {
            crate::tools::fix_path();
            hub3.agents.forget_probes();
            let s = hub3.settings.read().unwrap().clone();
            let a = hub3.agents.detect(&s, &hub3.accounts, true);
            let t = hub3.agents.legacy_tools(&s, &hub3.accounts, false);
            (a, t)
        })
        .await
        .unwrap_or_default();
        {
            let mut g = jobs().lock().unwrap();
            if let Some(j) = g.get_mut(&agent_id) {
                j.running = false;
                j.ok = Some(ok);
                j.error = error;
                j.error_detail = error_detail;
                j.to = agents.iter().find(|a| a.id == agent_id).and_then(|a| a.version.clone());
                j.finished_at = Some(crate::util::now_ms());
            }
        }
        latest_cache().lock().unwrap().remove(&agent_id);
        if ok {
            hub2.invalidate_tool_commands(agent_id.as_str());
        }
        publish(
            &hub2,
            &agent_id,
            None,
            Some(serde_json::to_value(&agents).unwrap_or(Value::Null)),
            Some(serde_json::to_value(&tools).unwrap_or(Value::Null)),
        );
    });
    Ok(json!({ "started": true }))
}

fn publish(hub: &Hub, agent_id: &AgentId, line: Option<&str>, agents: Option<Value>, tools: Option<Value>) {
    let job = {
        let g = jobs().lock().unwrap();
        let mut j = g.get(agent_id).cloned().unwrap_or_default();
        if line.is_some() {
            j.output.clear();
        }
        j
    };
    let (legacy_tool, _) = agent_id.to_legacy_pair();
    let mut p = json!({
        "agent": agent_id.as_str(),
        "tool": legacy_tool,
        "job": job,
    });
    if let Some(l) = line {
        p["line"] = json!(l);
    }
    if let Some(a) = agents {
        p["agents"] = a;
    }
    if let Some(t) = tools {
        p["tools"] = t;
    }
    hub.publish(None, methods::EV_AGENTS_UPDATING, p);
}

/// Spinners redraw with \r and colour codes; keep the readable text
fn clean(s: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(\x07|\x1b\\)|\x1b[()][A-Z0-9]").unwrap());
    re.replace_all(s, "").trim().to_string()
}

async fn run(hub: &Arc<Hub>, agent_id: &AgentId, path: &Path, args: &[String]) -> Result<bool> {
    use tokio::io::AsyncReadExt;
    let mut cmd: tokio::process::Command = crate::adapters::std_command(path, args).into();
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("NO_COLOR", "1")
        .current_dir(crate::paths::home());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    crate::proctree::prepare(&mut cmd);
    let line = |l: &str| {
        let l = clean(l);
        if l.is_empty() {
            return;
        }
        {
            let mut g = jobs().lock().unwrap();
            let Some(j) = g.get_mut(agent_id) else { return };
            if j.output.back() == Some(&l) {
                return;
            }
            j.output.push_back(l.clone());
            while j.output.len() > KEEP_LINES {
                j.output.pop_front();
            }
        }
        publish(hub, agent_id, Some(&l), None, None);
    };
    line(&format!("$ {} {}", path.display(), args.join(" ")));
    let mut child = crate::proctree::spawn(cmd).map_err(|e| {
        AppError::i18n(
            "toolUpdate.spawnFailed",
            format!("Failed to start update command: {e}"),
        )
        .param("cause", e.to_string())
    })?;
    let tree = crate::proctree::Tree::attach(&child);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    for r in [
        child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        child.stderr.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut r = r;
            let mut buf = [0u8; 4096];
            let mut acc = Vec::new();
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        let _ = tx.send(std::mem::take(&mut acc));
                    } else {
                        acc.push(b);
                    }
                }
            }
            if !acc.is_empty() {
                let _ = tx.send(acc);
            }
        });
    }
    drop(tx);
    let deadline = tokio::time::Instant::now() + MAX_RUN;
    let mut open = true;
    let status = loop {
        tokio::select! {
            l = rx.recv(), if open => match l {
                Some(b) => line(&String::from_utf8_lossy(&b)),
                None => open = false,
            },
            st = child.wait() => break st?,
            _ = tokio::time::sleep_until(deadline) => {
                tree.kill();
                let _ = child.wait().await;
                let minutes = MAX_RUN.as_secs() / 60;
                bail!(
                    AppError::timeout(
                        "toolUpdate.timeout",
                        format!("Update command did not finish within {minutes} minutes and was stopped"),
                    )
                    .param("minutes", minutes)
                );
            }
        }
    };
    // Output still buffered after exit
    while let Ok(Some(b)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
        line(&String::from_utf8_lossy(&b));
    }
    // Some updaters hand over to a helper that replaces the executable after they exit; dropping the tree would kill it
    std::mem::forget(tree);
    if !status.success() {
        line(&format!("exit {}", status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into())));
    }
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_escapes() {
        assert_eq!(clean("\x1b[32m✔\x1b[0m Updated to 1.2.3  "), "✔ Updated to 1.2.3");
        assert_eq!(clean("\x1b[?25l\x1b[2K"), "");
        assert_eq!(clean("\x1b]0;title\x07done"), "done");
    }

    #[test]
    fn npm_install_detected() {
        assert_eq!(install_via(Path::new("/usr/lib/node_modules/@openai/codex/bin/codex.js")), "npm");
        assert_eq!(install_via(Path::new(r"C:\Users\a\AppData\Roaming\npm\codebuddy.cmd")), "npm");
        assert_eq!(install_via(Path::new("/nonexistent/.local/bin/kiro-cli")), "native");
    }
}
