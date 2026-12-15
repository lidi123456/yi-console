//! Built-in zero-dependency Pi extension (`yi-pi-bridge.mjs`) that:
//! 1. Registers session-scoped MCP servers via Pi's native `pi.registerMcpServer(name, config)` API
//!    without modifying `~/.pi/agent/mcp.json` or project `.pi/mcp.json`.
//! 2. Enforces Yi Console permission modes (`default` / `acceptEdits` / `plan` / `bypass`) via Pi's
//!    `tool_call` lifecycle hook and `ctx.ui.confirm(...)`, supporting live mid-session switches.

use anyhow::Result;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Prefix used in `ctx.ui.confirm(title, message)` by `yi-pi-bridge.mjs` so the Pi RPC adapter
/// can decode structured tool approval metadata (`toolCallId`, `toolName`, `input`).
pub const PERM_TITLE_PREFIX: &str = "YI_PERM:";

const BRIDGE_FILENAME: &str = "yi-pi-bridge-v1.mjs";

const BRIDGE_JS: &str = r#"import fs from "node:fs";

const READ_ONLY_TOOLS = new Set([
  "read",
  "grep",
  "find",
  "ls",
  "tool_search",
  "list_mcp_resources",
  "list_mcp_resource_templates",
  "read_mcp_resource",
]);

const EDIT_TOOLS = new Set(["edit", "write"]);

const BUILTIN_GATEWAY_PREFIXES = [
  "mcp__yi_console__",
  "mcp__yi_memory__",
  "mcp__yi_browser__",
  "mcp__yi_session__",
  "mcp__yi_review__",
  "mcp__yi_bot__",
  "mcp__yi_task__",
  "mcp__yi_mcp__",
  "mcp__yi_notes__",
];

const BUILTIN_GATEWAY_EXACT = new Set([
  "mcp__yi_computer_use__desktop_guide",
]);

function loadJson(filePath) {
  if (!filePath) return null;
  try {
    return JSON.parse(fs.readFileSync(filePath, "utf8"));
  } catch {
    return null;
  }
}

function readPermMode(permPath, fallback) {
  if (!permPath) return fallback;
  try {
    const value = fs.readFileSync(permPath, "utf8").trim();
    return value || fallback;
  } catch {
    return fallback;
  }
}

function summarizeToolCall(toolName, input) {
  if (!input || typeof input !== "object") return toolName;
  if (typeof input.command === "string" && input.command.trim()) {
    return `${toolName}: ${input.command.trim().slice(0, 200)}`;
  }
  const target = input.path || input.file_path || input.filePath;
  if (typeof target === "string" && target.trim()) {
    return `${toolName}: ${target.trim()}`;
  }
  return toolName;
}

export default function (pi) {
  const cfgPath = process.env.YI_PI_CONFIG_FILE;
  const permPath = process.env.YI_PI_PERM_FILE;
  const cfg = loadJson(cfgPath) || {};
  const initialMode = typeof cfg.permMode === "string" && cfg.permMode ? cfg.permMode : "default";

  const autoAllowPrefixes = new Set(BUILTIN_GATEWAY_PREFIXES);
  if (Array.isArray(cfg.autoAllowServers)) {
    for (const server of cfg.autoAllowServers) {
      if (typeof server === "string" && server.trim()) {
        const norm = server.trim().replace(/[^A-Za-z0-9_]/g, "_");
        autoAllowPrefixes.add(`mcp__${norm}__`);
      }
    }
  }

  if (cfg.mcpServers && typeof cfg.mcpServers === "object" && typeof pi.registerMcpServer === "function") {
    for (const [name, serverCfg] of Object.entries(cfg.mcpServers)) {
      try {
        pi.registerMcpServer(name, serverCfg);
      } catch (err) {
        process.stderr.write(`[yi-pi-bridge] registerMcpServer(${name}) failed: ${err}\n`);
      }
    }
  }

  pi.on("tool_call", async (event, ctx) => {
    const mode = readPermMode(permPath, initialMode);
    if (mode === "bypass") return undefined;

    const toolName = String(event?.toolName || "");
    const lower = toolName.toLowerCase();
    if (READ_ONLY_TOOLS.has(lower)) return undefined;
    if (BUILTIN_GATEWAY_EXACT.has(toolName)) return undefined;
    for (const prefix of autoAllowPrefixes) {
      if (toolName.startsWith(prefix)) return undefined;
    }

    if (mode === "plan") {
      return {
        block: true,
        reason: `Tool "${toolName}" is blocked in read-only plan mode. Switch out of plan mode to modify files or run commands.`,
      };
    }

    if (mode === "acceptEdits" && EDIT_TOOLS.has(lower)) {
      return undefined;
    }

    if (!ctx?.ui || typeof ctx.ui.confirm !== "function") {
      return undefined;
    }

    const payload = JSON.stringify({
      toolCallId: event?.toolCallId || "",
      toolName,
      input: event?.input ?? {},
    });
    const summary = summarizeToolCall(toolName, event?.input);
    const ok = await ctx.ui.confirm(`YI_PERM:${payload}`, summary);
    if (!ok) {
      return {
        block: true,
        reason: `User rejected ${toolName}.`,
      };
    }
    return undefined;
  });
}
"#;

/// RAII handle for per-launch Pi bridge config and live permission-mode files.
pub struct PiBridgeGuard {
    pub extension_path: PathBuf,
    pub config_path: PathBuf,
    pub perm_path: PathBuf,
}

impl PiBridgeGuard {
    pub fn prepare(
        mcp_servers: &[Value],
        allow_mcp: &[String],
        perm_mode: &str,
    ) -> Result<Self> {
        let dir = crate::paths::base_dir().join("runtime");
        Self::prepare_in(&dir, mcp_servers, allow_mcp, perm_mode)
    }

    pub(crate) fn prepare_in(
        runtime_dir: &Path,
        mcp_servers: &[Value],
        allow_mcp: &[String],
        perm_mode: &str,
    ) -> Result<Self> {
        std::fs::create_dir_all(runtime_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(runtime_dir, std::fs::Permissions::from_mode(0o700));
        }

        let extension_path = runtime_dir.join(BRIDGE_FILENAME);
        let needs_write = std::fs::read_to_string(&extension_path)
            .map(|existing| existing != BRIDGE_JS)
            .unwrap_or(true);
        if needs_write {
            let tmp = runtime_dir.join(format!("{BRIDGE_FILENAME}.tmp-{}", uuid::Uuid::new_v4()));
            std::fs::write(&tmp, BRIDGE_JS)?;
            let _ = std::fs::rename(&tmp, &extension_path).or_else(|_| {
                let r = std::fs::write(&extension_path, BRIDGE_JS);
                let _ = std::fs::remove_file(&tmp);
                r
            });
        }

        let token = uuid::Uuid::new_v4().to_string();
        let config_path = runtime_dir.join(format!("pi-cfg-{token}.json"));
        let perm_path = runtime_dir.join(format!("pi-perm-{token}.txt"));

        let cfg = build_bridge_config(mcp_servers, allow_mcp, perm_mode);
        write_restricted(&config_path, &serde_json::to_vec(&cfg)?)?;
        write_restricted(&perm_path, perm_mode.as_bytes())?;

        Ok(Self {
            extension_path,
            config_path,
            perm_path,
        })
    }

    /// Update the permission mode on disk so `yi-pi-bridge` picks it up immediately on the next `tool_call`.
    pub fn set_perm_mode(&self, mode: &str) {
        let _ = write_restricted(&self.perm_path, mode.as_bytes());
    }
}

impl Drop for PiBridgeGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.config_path);
        let _ = std::fs::remove_file(&self.perm_path);
    }
}

/// Convert `mcp::inject` normalized server JSON entries into Pi's `registerMcpServer` config map.
pub(crate) fn build_bridge_config(
    mcp_servers: &[Value],
    allow_mcp: &[String],
    perm_mode: &str,
) -> Value {
    let mut map = Map::new();
    for srv in mcp_servers {
        let Some(name) = srv["name"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let entry = if srv["type"].as_str() == Some("http") {
            let mut headers = Map::new();
            for h in srv["headers"].as_array().into_iter().flatten() {
                if let (Some(k), Some(v)) = (h["name"].as_str(), h["value"].as_str()) {
                    headers.insert(k.to_string(), json!(v));
                }
            }
            json!({
                "type": "http",
                "url": srv["url"],
                "headers": headers,
                "exposure": "direct",
            })
        } else {
            let mut env = Map::new();
            for e in srv["env"].as_array().into_iter().flatten() {
                if let (Some(k), Some(v)) = (e["name"].as_str(), e["value"].as_str()) {
                    env.insert(k.to_string(), json!(v));
                }
            }
            json!({
                "type": "stdio",
                "command": srv["command"],
                "args": srv["args"],
                "env": env,
                "exposure": "direct",
            })
        };
        map.insert(name.to_string(), entry);
    }
    json!({
        "permMode": perm_mode,
        "mcpServers": map,
        "autoAllowServers": allow_mcp,
    })
}

fn write_restricted(path: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
    }
    crate::util::restrict_file(path);
    Ok(())
}
