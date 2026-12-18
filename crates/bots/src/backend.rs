//! Trait boundary between `yi-bots` and its host daemon (`yi-agentd`).
//!
//! Keeping this boundary trait-based lets `yi-bots` run directly in-process inside
//! `yi-agentd` without circular crate dependencies, while making the entire Bot engine
//! and YCP connector gateway unit-testable with an in-memory mock backend.

use anyhow::Result;
use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Summary of the local host environment where this daemon runs.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    pub id: String,
    pub name: String,
    pub home: String,
    pub os: String,
    pub arch: String,
    pub computer_use: bool,
    pub browser_use: bool,
    #[serde(default)]
    pub agents: Vec<Value>,
    pub tools: Vec<Value>,
}

/// Direct in-process operations `yi-bots` invokes on `yi-agentd`.
pub trait DaemonBackend: Send + Sync + 'static {
    /// Local host metadata (os, arch, home, installed tools, computerUse/browserUse support).
    fn host_info(&self) -> HostInfo;

    /// Base data directory (e.g. `~/.yi-console`) for `bots.db` and `connector-gateway.json`.
    fn data_dir(&self) -> PathBuf;

    /// Execute a local daemon RPC method directly (e.g. `session.create`, `session.send`,
    /// `session.history`, `session.interrupt`, `session.kill`, `session.delete`,
    /// `session.compact`, `session.setSystemPrompt`, `session.setBot`, `session.computerUse`,
    /// `session.browserUse`, `computerUse.status`, `git.worktreeAdd`, `git.worktreeRemove`,
    /// `git.changes`, `fs.mkdir`, `tools.models`).
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value>>;

    /// Broadcast a `bots.event` notification to all connected clients (desktop, mobile, web).
    fn emit_bot_event(&self, event: Value);

    /// Emit a numbered, persisted, broadcast session event onto `session_id` through `Hub::emit`.
    fn emit_session_event(&self, _session_id: &str, _body: yi_proto::EventBody) -> Result<()> {
        Ok(())
    }

    /// Return all enabled AI agent IDs on this host that support MCP (used by Bot/Task validation
    /// and discovery instead of a hardcoded tool list).
    fn mcp_supported_agents(&self) -> Vec<String> {
        let info = self.host_info();
        info.agents
            .iter()
            .filter(|a| {
                a["enabled"].as_bool().unwrap_or(true)
                    && a["capabilities"]["mcp"].as_bool().unwrap_or(false)
            })
            .filter_map(|a| a["id"].as_str().map(str::to_string))
            .collect()
    }

    /// Whether an owner-sent message starting with `/` should bypass Bot prompt injection
    /// (SOUL / memories / SOPs) and go straight to the underlying session as a slash command.
    ///
    /// Agents with `capabilities.slashCommands.skillAtZero == true` treat any leading `/` as
    /// a native command or skill; agents with `skillAtZero == false` only treat built-in
    /// control commands (`/compact`, `/review`, `/init`) as bypass commands.
    fn is_bot_slash_bypass(&self, agent_id: &str, text: &str) -> bool {
        let trimmed = text.trim_start();
        if !trimmed.starts_with('/') {
            return false;
        }
        let info = self.host_info();
        let skill_at_zero = info
            .agents
            .iter()
            .find(|a| a["id"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(agent_id)))
            .and_then(|a| a["capabilities"]["slashCommands"]["skillAtZero"].as_bool())
            .unwrap_or(true);
        if skill_at_zero {
            true
        } else {
            matches!(
                trimmed.split_whitespace().next(),
                Some("/compact" | "/review" | "/init")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bots_backend_contains_zero_concrete_agent_names() {
        let full = include_str!("backend.rs").replace("\r\n", "\n");
        let (prod, _) = full
            .split_once("\n#[cfg(test)]\nmod tests")
            .expect("backend.rs has #[cfg(test)] mod tests");
        let forbidden = [
            "claude",
            "codex",
            "cursor",
            "kiro",
            "qoder",
            "codebuddy",
            "antigravity",
            "opencode",
            "pi",
            "devin",
            "grok",
        ];
        for (idx, line) in prod.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("").trim();
            if code.is_empty() {
                continue;
            }
            for chunk in code.split(|c: char| !c.is_ascii_alphanumeric()) {
                if chunk.is_empty() {
                    continue;
                }
                let mut words = vec![chunk.to_ascii_lowercase()];
                let bytes = chunk.as_bytes();
                let mut start = 0;
                for i in 1..bytes.len() {
                    let prev = bytes[i - 1];
                    let cur = bytes[i];
                    let next_lower = i + 1 < bytes.len() && bytes[i + 1].is_ascii_lowercase();
                    let boundary = (cur.is_ascii_uppercase() && prev.is_ascii_lowercase())
                        || (cur.is_ascii_uppercase() && prev.is_ascii_uppercase() && next_lower)
                        || (cur.is_ascii_digit() != prev.is_ascii_digit());
                    if boundary {
                        words.push(chunk[start..i].to_ascii_lowercase());
                        start = i;
                    }
                }
                if start > 0 && start < bytes.len() {
                    words.push(chunk[start..].to_ascii_lowercase());
                }
                for word in words {
                    assert!(
                        !forbidden.contains(&word.as_str()),
                        "bots/backend.rs:{} must not reference concrete agent `{word}` in `{code}`",
                        idx + 1
                    );
                }
            }
        }
    }
}
