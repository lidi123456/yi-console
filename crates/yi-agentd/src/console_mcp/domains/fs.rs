//! `fs` domain for `yi_console` and standalone external MCP (`yi-agentd mcp`):
//! strictly read-only workspace inspection (`list`, `read`, `grep`, `search`) bounded by
//! `CallerContext::check_path` (`allowedRoots` for external callers), backed by `crate::fsapi`.

use super::{blocking_val, CallCtx};
use crate::capabilities::CallerContext;
use crate::hub::Hub;
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{
    fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy,
};
use serde_json::{json, Value};
use yi_proto::ExternalMcpTier;

pub const NAME: &str = "fs";
pub const SUMMARY: &str = "Read-only workspace file inspection within authorized roots (list, read, grep, search).";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

fn resolve_checked_path(
    hub: &Hub,
    caller: &CallerContext,
    raw_opt: Option<&str>,
) -> Result<String, Value> {
    let checked = caller
        .resolve_and_check_path(hub, raw_opt)
        .map_err(|msg| tool_error(&msg))?;
    Ok(checked.to_string_lossy().into_owned())
}

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller = ctx.caller;
    match act.name {
        "list" => {
            let path = match resolve_checked_path(hub, caller, args["path"].as_str()) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let show_hidden = args["showHidden"].as_bool().unwrap_or(false);
            blocking_val(move || match crate::fsapi::list(&path, show_hidden) {
                Ok(v) => {
                    let n = v["entries"].as_array().map(Vec::len).unwrap_or(0);
                    tool_ok(&format!("Listed {n} entry(ies) in {path}."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "read" => {
            let Some(raw) = args["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return fq_schema_error(NAME, act, "Missing required `path`.");
            };
            let path = match resolve_checked_path(hub, caller, Some(raw)) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let tail = args["tail"].as_bool().unwrap_or(false);
            let start_line = args["startLine"].as_u64().map(|n| n.max(1) as usize);
            let end_line = args["endLine"].as_u64().map(|n| n.max(1) as usize);
            blocking_val(move || match crate::fsapi::read(&path, tail) {
                Ok(mut v) => {
                    if let (Some(text), true) = (
                        v["content"].as_str().map(str::to_string),
                        start_line.is_some() || end_line.is_some(),
                    ) {
                        let lines: Vec<&str> = text.lines().collect();
                        let total = lines.len();
                        let s = start_line.unwrap_or(1).saturating_sub(1).min(total);
                        let e = end_line.unwrap_or(total).min(total);
                        let sliced = if s < e { lines[s..e].join("\n") } else { String::new() };
                        v["content"] = json!(sliced);
                        v["totalLines"] = json!(total);
                        v["startLine"] = json!(s + 1);
                        v["endLine"] = json!(e);
                    }
                    tool_ok(&format!("Read file {path}."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "grep" => {
            let Some(query) = args["query"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                return fq_schema_error(NAME, act, "Missing required `query`.");
            };
            let root = match resolve_checked_path(hub, caller, args["root"].as_str()) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let limit = args["limit"].as_u64().unwrap_or(100).clamp(1, 500) as usize;
            let opts = crate::fsapi::GrepOpts {
                case_sensitive: args["caseSensitive"].as_bool().unwrap_or(false),
                whole_word: args["wholeWord"].as_bool().unwrap_or(false),
                regex: args["regex"].as_bool().unwrap_or(false),
                include: args["include"].as_str().unwrap_or("").trim().to_string(),
                exclude: args["exclude"].as_str().unwrap_or("").trim().to_string(),
                ..Default::default()
            };
            blocking_val(move || match crate::fsapi::grep(&root, &query, &opts, limit) {
                Ok(v) => {
                    let count = v["hits"].as_array().map(Vec::len).unwrap_or(0);
                    tool_ok(&format!("Found {count} match(es) for `{query}` in {root}."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "search" => {
            let Some(query) = args["query"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                return fq_schema_error(NAME, act, "Missing required `query`.");
            };
            let root = match resolve_checked_path(hub, caller, args["root"].as_str()) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let limit = args["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
            blocking_val(move || match crate::fsapi::search(&root, &query, limit) {
                Ok(v) => {
                    let count = v.as_array().map(Vec::len).unwrap_or(0);
                    tool_ok(
                        &format!("Found {count} file(s) matching `{query}` in {root}."),
                        json!({ "matches": v }),
                    )
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        _ => tool_error(&format!("Unknown fs action: {}", act.name)),
    }
}

pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "list",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List files and directories inside an authorized path.",
        notes: "Strictly read-only; defaults to caller's effective cwd.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Optional directory path (defaults to caller cwd)"},
                "showHidden": {"type": "boolean", "description": "Include dotfiles/hidden entries (default false)"}
            }
        }),
        example: || json!({"showHidden": false}),
    },
    ActionDef {
        name: "read",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Read a text file inside authorized roots, with optional 1-based `startLine`/`endLine` range or `tail`.",
        notes: "Relative paths resolve against caller's effective cwd. Reads at most 1 MiB from the file (from byte 0 when `tail: false`, or the trailing 1 MiB when `tail: true`), then applies optional 1-based `startLine`/`endLine` slicing to that buffer—for files > 1 MiB with `tail: true`, line numbers are relative to the trailing 1 MiB slice, not line 1 of the file.",
        input_schema: || json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": {"type": "string", "description": "File path (absolute or relative to caller cwd)"},
                "tail": {"type": "boolean", "description": "For files larger than 1 MiB, read the trailing 1 MiB instead of the first 1 MiB (default false)"},
                "startLine": {"type": "integer", "minimum": 1, "description": "Optional 1-based inclusive start line within the read buffer"},
                "endLine": {"type": "integer", "minimum": 1, "description": "Optional 1-based inclusive end line within the read buffer"}
            }
        }),
        example: || json!({"path": "Cargo.toml", "startLine": 1, "endLine": 40}),
    },
    ActionDef {
        name: "grep",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Search file contents inside an authorized directory (substring or regex, optional include/exclude globs).",
        notes: "Strictly read-only.",
        input_schema: || json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "root": {"type": "string", "description": "Optional root directory to search (defaults to caller cwd)"},
                "query": {"type": "string", "description": "Literal substring (default) or regex pattern when `regex: true`"},
                "regex": {"type": "boolean", "description": "Interpret `query` as a regular expression (default false: literal substring)"},
                "caseSensitive": {"type": "boolean", "description": "Case-sensitive matching (default false)"},
                "wholeWord": {"type": "boolean", "description": "Match whole words only (default false)"},
                "include": {"type": "string", "description": "Comma-separated include globs (e.g. '*.rs,*.ts')"},
                "exclude": {"type": "string", "description": "Comma-separated exclude globs"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Max matches to return (default 100)"}
            }
        }),
        example: || json!({"query": "CollabManager", "include": "*.rs", "limit": 50}),
    },
    ActionDef {
        name: "search",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Fuzzy-search file paths inside an authorized directory.",
        notes: "Strictly read-only.",
        input_schema: || json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "root": {"type": "string", "description": "Optional root directory to search (defaults to caller cwd)"},
                "query": {"type": "string", "description": "Fuzzy file-path search query"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Max file paths to return (default 50)"}
            }
        }),
        example: || json!({"query": "collab", "limit": 30}),
    },
];
