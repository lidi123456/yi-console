//! `memory` domain for `yi_console` (host/project personal long-term memory).

use super::{blocking_val, CallCtx};
use crate::hub::Hub;
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy};
use serde_json::{json, Value};
use std::path::Path;
use yi_proto::{DaemonSettings, EventBody, ExternalMcpTier, MemoryScope};

pub const NAME: &str = "memory";
pub const SUMMARY: &str = "Personal host/project long-term memories outside git (progressive disclosure, undo, scan import).";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller_sid = ctx.caller.session_id_for_events().unwrap_or("");
    let cwd = match ctx.caller.resolve_and_check_path(hub, args["cwd"].as_str()) {
        Ok(p) => p,
        Err(msg) => return tool_error(&msg),
    };
    let readonly_memory = ctx.readonly_memory;
    let settings = ctx.settings;
    match act.name {
        "list" => {
            let (h, p, a) = (hub.clone(), cwd, args);
            blocking_val(move || h.memories.call_list(&p, &a)).await
        }
        "read" => {
            let (h, p, a) = (hub.clone(), cwd, args);
            blocking_val(move || h.memories.call_read(&p, &a)).await
        }
        "search" => {
            let (h, p, a) = (hub.clone(), cwd, args);
            blocking_val(move || h.memories.call_search(&p, &a)).await
        }
        "scan_import" => {
            let (h, p) = (hub.clone(), cwd);
            blocking_val(move || call_memory_scan_import(&h, &p)).await
        }
        "save" => {
            let (h, sid, p, s, a) = (
                hub.clone(),
                caller_sid.to_string(),
                cwd,
                settings.clone(),
                args,
            );
            blocking_val(move || h.memories.call_save(&h, &sid, &p, readonly_memory, &s, &a)).await
        }
        "delete" => {
            let (h, sid, p, s, a) = (
                hub.clone(),
                caller_sid.to_string(),
                cwd,
                settings.clone(),
                args,
            );
            blocking_val(move || h.memories.call_delete(&h, &sid, &p, readonly_memory, &s, &a)).await
        }
        "move" => {
            let (h, sid, p, s, a) = (
                hub.clone(),
                caller_sid.to_string(),
                cwd,
                settings.clone(),
                args,
            );
            blocking_val(move || call_memory_move(&h, &sid, &p, readonly_memory, &s, act, &a)).await
        }
        "undo" => {
            let (h, sid, p, s, a) = (
                hub.clone(),
                caller_sid.to_string(),
                cwd,
                settings.clone(),
                args,
            );
            blocking_val(move || call_memory_undo(&h, &sid, &p, readonly_memory, &s, act, &a)).await
        }
        _ => tool_error(&format!("Unknown action: {NAME}.{}", act.name)),
    }
}

fn call_memory_scan_import(hub: &Hub, cwd: &Path) -> Value {
    let (candidates, project) = hub
        .memories
        .store
        .scan_import_with_agents(Some(cwd), hub.agents.builtins());
    if candidates.is_empty() {
        return tool_ok(
            "No external rule/memory files found to import for this host/project.",
            json!({"project": project, "candidates": []}),
        );
    }
    let mut text = format!("Found {} importable rule/memory file(s):\n", candidates.len());
    for c in &candidates {
        text.push_str(&format!(
            "- [{}] suggested `{}:{}` ({}) — {}\n  path: {}\n",
            c.source,
            c.suggested_scope.as_str(),
            c.suggested_id,
            c.title,
            c.description,
            c.path
        ));
    }
    tool_ok(&text, json!({"project": project, "candidates": candidates}))
}

fn call_memory_move(
    hub: &Hub,
    sid: &str,
    cwd: &Path,
    readonly_memory: bool,
    settings: &DaemonSettings,
    act: &ActionDef,
    args: &Value,
) -> Value {
    let policy = match hub.memories.guard_write(hub, sid, readonly_memory, settings) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if policy == "confirm" {
        return tool_error("Host memory write policy is 'confirm'; AI cannot directly move memories across scopes");
    }
    let Some(id) = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error("memory", act, "Missing required `id`.");
    };
    let Ok(from_scope) = serde_json::from_value::<MemoryScope>(args["fromScope"].clone()) else {
        return fq_schema_error("memory", act, "`fromScope` must be \"global\" or \"project\".");
    };
    let Ok(to_scope) = serde_json::from_value::<MemoryScope>(args["toScope"].clone()) else {
        return fq_schema_error("memory", act, "`toScope` must be \"global\" or \"project\".");
    };
    let new_id = args["newId"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let resolved_proj = hub.memories.store.resolve_project(cwd);
    let from_key = if from_scope == MemoryScope::Project {
        match resolved_proj.as_ref() {
            Some(p) => Some(p.key.as_str()),
            None => return tool_error("Current directory is not recognized as a project; cannot move memory from project scope"),
        }
    } else {
        None
    };
    let to_key = if to_scope == MemoryScope::Project {
        match resolved_proj.as_ref() {
            Some(p) => Some(p.key.as_str()),
            None => return tool_error("Current directory is not recognized as a project; cannot move memory to project scope"),
        }
    } else {
        None
    };
    match hub
        .memories
        .store
        .move_entry(from_scope, from_key, id, to_scope, to_key, Some(cwd), new_id)
    {
        Ok(out) => {
            if !sid.is_empty() {
                hub.desktop_event(
                    sid,
                    EventBody::Memory {
                        action: "saved".into(),
                        scope: out.entry.meta.scope,
                        project_key: out.entry.meta.project_key.clone(),
                        project_name: out.project_name.clone(),
                        id: out.entry.meta.id.clone(),
                        title: out.entry.meta.title.clone(),
                        description: out.entry.meta.description.clone(),
                        mode: out.entry.meta.mode,
                        undo_id: Some(out.undo_id.clone()),
                        pending_id: None,
                    },
                );
            }
            hub.memory_changed();
            tool_ok(
                &format!(
                    "Moved memory `{}:{}` -> `{}:{}` (undoId: {}).",
                    from_scope.as_str(),
                    id,
                    out.entry.meta.scope.as_str(),
                    out.entry.meta.id,
                    out.undo_id
                ),
                json!({"entry": out.entry.meta, "undoId": out.undo_id}),
            )
        }
        Err(e) => tool_error(&e.to_string()),
    }
}

fn call_memory_undo(
    hub: &Hub,
    sid: &str,
    cwd: &Path,
    readonly_memory: bool,
    settings: &DaemonSettings,
    act: &ActionDef,
    args: &Value,
) -> Value {
    let policy = match hub.memories.guard_write(hub, sid, readonly_memory, settings) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if policy == "confirm" {
        return tool_error("Host memory write policy is 'confirm'; AI cannot directly undo memory changes");
    }
    let Some(undo_id) = args["undoId"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return fq_schema_error("memory", act, "Missing required `undoId`.");
    };
    let allowed_project_key = hub.memories.store.resolve_project(cwd).map(|p| p.key);
    match hub
        .memories
        .store
        .undo_scoped(undo_id, allowed_project_key.as_deref())
    {
        Ok(out) => {
            hub.memory_changed();
            tool_ok(
                &format!(
                    "Undid memory {} for `{}:{}`.",
                    out.action,
                    out.scope.as_str(),
                    out.id
                ),
                json!({"ok": true, "action": out.action, "scope": out.scope, "id": out.id}),
            )
        }
        Err(e) => tool_error(&e.to_string()),
    }
}


pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "list",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::ALL,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List available personal environment memories (titles, descriptions, modes) for this host and current project.",
        notes: "Optional `scope`: \"all\" (default), \"global\", or \"project\".",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "scope": {"type": "string", "enum": ["all", "global", "project"], "description": "Filter by scope (default: all)"},
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            }
        }),
        example: || json!({"scope": "all"}),
    },
    ActionDef {
        name: "read",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::ALL,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Read full Markdown content of one or more personal memories by id.",
        notes: "Pass `id` (and optional `scope`) or `items: [{scope?, id}]` for batch reads. Project scope overrides global when scope is omitted.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "Memory id to read (provide `id` or `items`)"},
                "scope": {"type": "string", "enum": ["global", "project"], "description": "Optional scope; when omitted, `project` overrides `global`"},
                "items": {
                    "type": "array",
                    "description": "Batch read list of `{scope?, id}` entries (up to 10)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "scope": {"type": "string", "enum": ["global", "project"]},
                            "id": {"type": "string"}
                        },
                        "required": ["id"]
                    }
                },
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            }
        }),
        example: || json!({"id": "local-build", "scope": "project"}),
    },
    ActionDef {
        name: "search",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::ALL,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Search global and current-project personal memories by keyword.",
        notes: "Supports Chinese and English keywords; matches id, title, tags, description, and body.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query"},
                "scope": {"type": "string", "enum": ["global", "project"], "description": "Optional scope filter (omit to search both global and project)"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 30, "description": "Max hits to return (default 10)"},
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            },
            "required": ["query"]
        }),
        example: || json!({"query": "build", "limit": 10}),
    },
    ActionDef {
        name: "scan_import",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::ALL,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Scan external tool rule/memory files (CLAUDE.md, .cursor/rules, GEMINI.md, etc.) available for import.",
        notes: "Strictly read-only scan; optional `cwd` for external callers.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            }
        }),
        example: || json!({}),
    },
    ActionDef {
        name: "save",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Create or update a personal environment memory outside the git repo.",
        notes: "Check existing topics first and reuse `id` when updating. Use `scope: \"project\"` for repo-specific paths/scripts and `scope: \"global\"` for host-wide preferences (when omitted, defaults to `project` if in a project directory, else `global`). Keep `mode: \"on-demand\"` (default) unless a short rule must be injected into every turn of every session (`always`). Never store passwords, API keys, tokens, or private keys. Respects host writePolicy (`direct` writes immediately; `confirm` queues an approval card; `readonly` or `plan` mode rejects writes).",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "Short kebab-case ASCII id (1-64 chars)"},
                "scope": {"type": "string", "enum": ["global", "project"], "description": "Target scope (defaults to `project` when in a project directory, else `global`)"},
                "title": {"type": "string", "description": "Short human-readable topic title"},
                "description": {"type": "string", "description": "One-line trigger description explaining WHEN to read this memory"},
                "mode": {"type": "string", "enum": ["on-demand", "always"], "description": "`on-demand` (default, read when relevant) or `always` (auto-injected into every prompt—use sparingly for brief mandatory rules)"},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional search tags"},
                "content": {"type": "string", "description": "Markdown body"},
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            },
            "required": ["id", "content"]
        }),
        example: || json!({"id": "local-build", "scope": "project", "title": "Local Build", "description": "How to build and test", "content": "Run `cargo test`."}),
    },
    ActionDef {
        name: "delete",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Delete an obsolete or incorrect personal memory (soft-deleted with undo history).",
        notes: "Requires explicit `scope` (\"global\" or \"project\") and `id`. Respects host writePolicy (`direct` or `confirm`; blocked in `readonly` / `plan` mode).",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "scope": {"type": "string", "enum": ["global", "project"], "description": "Scope of the memory to delete"},
                "id": {"type": "string", "description": "Memory id to delete"},
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            },
            "required": ["scope", "id"]
        }),
        example: || json!({"scope": "project", "id": "old-note"}),
    },
    ActionDef {
        name: "move",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Move a memory between global and project scope (or rename its id) with undo backup.",
        notes: "Requires `fromScope`, `toScope`, and `id`; optional `newId`. Only permitted when host memory `writePolicy` is `direct` (rejected when `writePolicy` is `confirm` or `readonly`, or in `plan` mode).",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "fromScope": {"type": "string", "enum": ["global", "project"], "description": "Source scope"},
                "toScope": {"type": "string", "enum": ["global", "project"], "description": "Destination scope"},
                "id": {"type": "string", "description": "Existing memory id"},
                "newId": {"type": "string", "description": "Optional new kebab-case id after moving"},
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            },
            "required": ["fromScope", "toScope", "id"]
        }),
        example: || json!({"fromScope": "project", "toScope": "global", "id": "style-pref"}),
    },
    ActionDef {
        name: "undo",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Undo a recent memory save, delete, or move using its `undoId`.",
        notes: "Verifies no conflicting external modification happened before restoring. Only permitted when host memory `writePolicy` is `direct` (rejected when `writePolicy` is `confirm` or `readonly`, or in `plan` mode).",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "undoId": {"type": "string", "description": "Undo revision id returned by save/delete/move"},
                "cwd": {"type": "string", "description": "Optional project directory path (for external MCP callers)"}
            },
            "required": ["undoId"]
        }),
        example: || json!({"undoId": "undo-123"}),
    },
];


