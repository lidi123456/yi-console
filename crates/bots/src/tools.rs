//! MCP tools the desktop app serves to Bot sessions (`yi_bot`) and task sessions (`yi_task`) through the hosts'
//! client MCP bridge.

use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const BOT_SERVER: &str = "yi_bot";
pub const TASK_SERVER: &str = "yi_task";
pub const DEFAULT_CONNECTOR_KIT_DIR: &str = "yi-connector-kit";

/// Marks results given while the app was offline, so the engine can find and replay those calls later
pub const OFFLINE_MARK: &str = "[yi-bots:offline]";

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required},
    })
}

fn ids() -> Value {
    json!({"type": "array", "items": {"type": "string"}})
}

/// Progressive 2-tool MCP surface for Bot sessions (`bot_guide` + `bot_call`).
/// Full per-action schemas live in `bot_action_schemas()` and are discovered on demand via `bot_guide`.
pub fn bot_tools() -> Vec<Value> {
    vec![
        tool(
            "bot_guide",
            "Inspect available `yi_bot` actions, fetch full JSON schemas for `bot_call`, or read version-matched Bot operational manuals (`topic`: config, connector_build, onboarding, review, connector:<id>, all). Omit all params for a compact grouped action directory.",
            json!({
                "action": {"type": "string", "description": "Optional action name (e.g. \"spawn_task\", \"update_config\") to inspect its full args schema, or \"all\" within a `group`"},
                "group": {"type": "string", "enum": ["tasks", "events", "memory", "config", "connectors", "all"], "description": "Optional action group filter"},
                "topic": {"type": "string", "description": "Optional operational manual topic: config, connector_build, onboarding, review, connector:<id>, or all"}
            }),
            &[],
        ),
        tool(
            "bot_call",
            "Execute a `yi_bot` action (e.g. `spawn_task`, `send_task`, `reply`, `close_task`, `sop_get`, `update_config`). Call `bot_guide` if unsure of parameters.",
            json!({
                "action": {"type": "string", "description": "Action name to execute"},
                "args": {"type": "object", "description": "Arguments object matching the action's inputSchema (omit or {} when no parameters are needed)"}
            }),
            &["action"],
        ),
    ]
}

pub const BOT_GROUPS: &[&str] = &["tasks", "events", "memory", "connectors", "config"];

/// Declarative entry for one concrete `yi_bot` action (single source of truth for schema, group, guide & unwrap).
pub struct BotActionDef {
    pub name: &'static str,
    pub group: &'static str,
    pub schema: Value,
}

/// Declarative entry for one concrete `yi_task` action (single source of truth for schema, offline replay, guide & unwrap).
pub struct TaskActionDef {
    pub name: &'static str,
    pub offline_replay: bool,
    pub schema: Value,
}

fn bot_action(
    group: &'static str,
    name: &'static str,
    description: &str,
    properties: Value,
    required: &[&str],
) -> BotActionDef {
    BotActionDef {
        name,
        group,
        schema: tool(name, description, properties, required),
    }
}

fn task_action(
    name: &'static str,
    offline_replay: bool,
    description: &str,
    properties: Value,
    required: &[&str],
) -> TaskActionDef {
    TaskActionDef {
        name,
        offline_replay,
        schema: tool(name, description, properties, required),
    }
}

/// Single declarative registry of all `yi_bot` actions (schema + group co-located).
pub fn bot_action_defs() -> Vec<BotActionDef> {
    vec![
        // tasks
        bot_action(
            "tasks",
            "spawn_task",
            "Start a task session for events. The original events are attached automatically; do not restate them.",
            json!({
                "event_ids": {"type": "array", "items": {"type": "string"}, "description": "Events this task handles; may be empty when the owner asked in this session directly"},
                "title": {"type": "string", "description": "Short title shown in the sidebar"},
                "request": {"type": "string", "description": "Only when the owner asked in this session directly: their request as they wrote it when it stands on its own; when it came out of your conversation (answers, a confirmed plan), written out with every fact and decision so a task that never saw the conversation can act on it"},
                "kind": {"type": "string", "enum": ["work", "connector"], "description": "connector: build a Yi Console connector with the connector SDK (always runs in scratch; workspace, cwd and mode are ignored). Default: work"},
                "note": {"type": "string", "description": "At most 30 words of routing information; never an implementation plan"},
                "ack": {"type": "string", "description": "With event_ids: one sentence for the requester, sent to the event's conversation as the task is created; names the object and the expected result"},
                "mode": {"type": "string", "enum": ["worktree", "repo", "scratch"], "description": "Isolation mode: worktree (own git worktree and branch, for changing files in a repo), repo (read-only in the project directory), or scratch (dedicated empty directory, no repo). Default: worktree when a workspace/cwd is used, scratch otherwise"},
                "workspace": {"type": ["string", "integer"], "description": "Workspace name, path or index from your configuration (omit for scratch mode)"},
                "cwd": {"type": "string", "description": "Ad-hoc directory path when the owner explicitly names a directory not in your workspaces (owner turns only)"},
                "host": {"type": "string", "description": "Host id for ad-hoc cwd or scratch mode (optional; defaults to the workspace's host or your own host)"},
                "tool": {"type": "string", "description": "Task tool, one of those listed under Environment; omit for the default"},
                "model": {"type": "string"},
                "sop": {"type": "string", "description": "SOP id (or exact name) from your Standard Operating Procedures section when the request matches one"},
                "branch_slug": {"type": "string", "description": "Optional semantic Git branch name for worktree mode using Conventional Branch format, e.g. feat/add-export or fix/build-script"},
                "computer_use": {"type": "boolean", "description": "true to let this task operate the host's desktop GUI (only when task.computerUse is enabled under Environment and the request genuinely needs GUI apps)"},
            }),
            &["title"],
        ),
        bot_action(
            "tasks",
            "attach",
            "Hand an event to a task that is already working on its conversation.",
            json!({"event_id": {"type": "string"}, "task_id": {"type": "string"}}),
            &["event_id", "task_id"],
        ),
        bot_action("events", "ignore", "Drop events that need no action.", json!({"event_ids": ids(), "reason": {"type": "string"}}), &["event_ids", "reason"]),
        bot_action(
            "tasks",
            "send_task",
            "Pass extra information to a running task, send review feedback to a `reviewing` or `ready` task, or pass mode=\"worktree\" to upgrade a read-only `repo` task in place to its own git worktree and branch after the owner confirms the plan. Grants no new permissions.",
            json!({
                "task_id": {"type": "string"},
                "text": {"type": "string"},
                "mode": {"type": "string", "enum": ["worktree"], "description": "Pass \"worktree\" to upgrade a read-only `repo` task in place to its own git worktree and branch, keeping the same task"},
            }),
            &["task_id", "text"],
        ),
        bot_action(
            "tasks",
            "accept_ready",
            "Approve a task in `reviewing` state after verifying its report against its SOP delivery criteria: promotes it to `ready` for the owner to inspect and optionally notifies them.",
            json!({
                "task_id": {"type": "string"},
                "notify": {"type": "boolean", "description": "Default true: notify the owner that the result is ready for review"},
                "summary": {"type": "string", "description": "Optional one-sentence review note shown to the owner"},
            }),
            &["task_id"],
        ),
        bot_action("tasks", "task_status", "State, last report and session of one task.", json!({"task_id": {"type": "string"}}), &["task_id"]),
        bot_action(
            "tasks",
            "list_tasks",
            "This Bot's tasks, newest first.",
            json!({"active_only": {"type": "boolean", "description": "Only open tasks: queued / working / needsYou / reviewing / ready (default true)"}}),
            &[],
        ),
        bot_action("tasks", "stop_task", "Stop a task.", json!({"task_id": {"type": "string"}, "reason": {"type": "string"}}), &["task_id"]),
        bot_action(
            "tasks",
            "close_task",
            "Close a task whose turn has ended (working, blocked, reviewing or ready; not running) when its outcome is settled: after relaying a ready/reviewing result that needs no review by the owner, or after a waiting report that already holds the result.",
            json!({
                "task_id": {"type": "string"},
                "result": {"type": "string", "enum": ["done", "failed"]},
                "summary": {"type": "string", "description": "One sentence on the outcome, shown on the task"},
            }),
            &["task_id", "result", "summary"],
        ),
        // events
        bot_action(
            "events",
            "reply",
            "Answer in an event's conversation, through the connector it came from.",
            json!({"event_id": {"type": "string"}, "text": {"type": "string"}}),
            &["event_id", "text"],
        ),
        bot_action(
            "events",
            "notify_human",
            "Ask the owner for something only they can do. Shows up as pending in the app and goes to the notify channels.",
            json!({"text": {"type": "string"}, "task_id": {"type": "string"}, "urgency": {"type": "string", "enum": ["low", "normal", "high"]}}),
            &["text"],
        ),
        bot_action("events", "read_event", "Full text of an event.", json!({"event_id": {"type": "string"}}), &["event_id"]),
        bot_action(
            "events",
            "read_thread",
            "Earlier messages of an event's conversation, from the plugin, page by page.",
            json!({"event_id": {"type": "string"}, "cursor": {"type": "string"}}),
            &["event_id"],
        ),
        // connectors
        bot_action("connectors", "connector_tools", "Tools offered by the connector instances this Bot uses.", json!({}), &[]),
        bot_action(
            "connectors",
            "connector_call",
            "Run a connector tool listed by connector_tools.",
            json!({
                "instance": {"type": "string"},
                "name": {"type": "string"},
                "input": {"type": "object"},
                "summary": {"type": "string", "description": "One sentence on what the call does, shown to the owner if it needs approval"},
            }),
            &["instance", "name"],
        ),
        bot_action(
            "events",
            "routine_done",
            "Close a routine run: result nothing (nothing worth reporting), done (with a one or two sentence summary) or failed (with why).",
            json!({
                "run_id": {"type": "string"},
                "result": {"type": "string", "enum": ["done", "nothing", "failed"]},
                "summary": {"type": "string"},
            }),
            &["run_id", "result"],
        ),
        // memory & SOPs
        bot_action("memory", "notes_read", "Your durable notes.", json!({}), &[]),
        bot_action("memory", "notes_write", "Replace your durable notes (keep them short).", json!({"text": {"type": "string"}}), &["text"]),
        bot_action(
            "memory",
            "memory_list",
            "List your durable memories (global preferences/facts and repository-specific pitfalls). Call before memory_save to avoid duplicates.",
            json!({
                "scope": {"type": ["string", "integer"], "description": "Omit to list all; pass \"\" for global only, or a workspace name/path/index for one repository"},
            }),
            &[],
        ),
        bot_action(
            "memory",
            "memory_save",
            "Save or update one concise durable memory (max 300 chars). Global memories require an owner or approval-review turn; task reports may only save repository-scoped pitfalls for that task's workspace; external event turns cannot write memories.",
            json!({
                "id": {"type": "string", "description": "Existing memory id to update; omit to add a new one"},
                "scope": {"type": ["string", "integer"], "description": "Omit or \"\" for global; pass a configured workspace name, path, index or host:cwd for a repository-specific pitfall"},
                "content": {"type": "string", "description": "One concise, reusable fact, preference or pitfall (max 300 chars)"},
            }),
            &["content"],
        ),
        bot_action(
            "memory",
            "memory_delete",
            "Delete an outdated or wrong memory by id.",
            json!({"id": {"type": "string"}}),
            &["id"],
        ),
        // config & setup
        bot_action("config", "get_config", "Your current configuration: name, workspaces, tools, triggers, notify, accept, allow list, budget, routines, sops, prompt.", json!({}), &[]),
        bot_action(
            "config",
            "update_config",
            "Change your configuration when the owner asks for it in this session. `changes` is a JSON merge patch over \
             get_config: objects merge, anything else (arrays included) replaces, so pass arrays in full. Instruction \
             changes are saved as a prompt revision the owner can restore and apply from your next turn. Changing accept \
             to auto, the allow list, a permission mode or enabling computer use waits for the owner to confirm in the app.",
            json!({
                "changes": {"type": "object", "description": "Fields to change, shaped like get_config"},
                "instances": new_instances(),
                "reason": {"type": "string", "description": "One sentence for the owner, in their language: what changes and why"},
            }),
            &["changes", "reason"],
        ),
        bot_action("config", "list_hosts", "Hosts of the owner's desktop app: id, name, connected, home directory.", json!({}), &[]),
        bot_action("config", "list_tools", "AI tools installed on a host (only those that can run a Bot or a task).", json!({"host": {"type": "string"}}), &["host"]),
        bot_action(
            "config",
            "list_models",
            "Models a tool offers on a host.",
            json!({"host": {"type": "string"}, "tool": {"type": "string"}}),
            &["host", "tool"],
        ),
        bot_action("config", "list_connectors", "Installed plugins: capabilities, permissions and the JSON schema of their configuration.", json!({}), &[]),
        bot_action("config", "list_instances", "Configured connector instances. Secret values show as ********.", json!({}), &[]),
        bot_action(
            "config",
            "request_secret",
            "Ask the owner to enter or replace secrets (tokens, keys) of a connector instance you use, e.g. when its token \
             was refused. They get a card in this session; the value goes straight into the configuration and you never see it.",
            json!({
                "instance_id": {"type": "string"},
                "fields": {"type": "array", "items": {"type": "string"}, "description": "Secret settings to ask for; default all of them"},
                "reason": {"type": "string", "description": "One sentence for the owner, in their language: why it is needed"},
            }),
            &["instance_id", "reason"],
        ),
        bot_action(
            "config",
            "propose_connector",
            "Submit a connector a task built, after you checked it, for the owner to review and install: a .yiconnector file or a \
             folder with connector.json and the component, on the task's host (relative paths start at the task's directory). \
             Nothing is installed until the owner confirms its permissions.",
            json!({"task_id": {"type": "string"}, "path": {"type": "string"}}),
            &["task_id", "path"],
        ),
        bot_action(
            "memory",
            "sop_get",
            "Read the latest versioned Standard Operating Procedures (SOPs) or a specific on-demand reference page. Omit `id` to list all SOPs with versions and reference slugs; pass `id` (and optional `reference`) for full procedure and delivery criteria.",
            json!({
                "id": {"type": "string", "description": "SOP id or exact name; omit to list all SOPs"},
                "reference": {"type": "string", "description": "Optional reference slug (e.g. pr-checklist) inside that SOP"}
            }),
            &[],
        ),
    ]
}

/// Complete catalog of concrete `yi_bot` action schemas (derived from `bot_action_defs()`).
pub fn bot_action_schemas() -> Vec<Value> {
    bot_action_defs().into_iter().map(|d| d.schema).collect()
}

/// Bot tools that only look things up for a configuration change
pub const SETUP_TOOLS: [&str; 5] = ["list_hosts", "list_tools", "list_models", "list_connectors", "list_instances"];

/// Progressive 2-tool MCP surface for Task sessions (`task_guide` + `task_call`).
/// Full per-action schemas live in `task_action_defs()` and are discovered on demand via `task_guide`.
pub fn task_tools() -> Vec<Value> {
    vec![
        tool(
            "task_guide",
            "Inspect available `yi_task` actions and args schemas (`action`), or read version-matched task manuals (`topic`: work, connector, desktop, all). Omit params to list all task actions and manual topics.",
            json!({
                "action": {"type": "string", "description": "Optional action name (`report`, `ack`, `handback`, `read_event`, `read_thread`, `connector_kit`, `sop_get`, or `all`) to inspect full inputSchema"},
                "topic": {"type": "string", "enum": ["work", "connector", "desktop", "all"], "description": "Optional manual topic to read"}
            }),
            &[],
        ),
        tool(
            "task_call",
            "Execute a `yi_task` action (`report`, `ack`, `handback`, `read_event`, `read_thread`, `connector_kit`, `sop_get`). Call `task_guide` if unsure of parameters.",
            json!({
                "action": {"type": "string", "description": "Action name to execute"},
                "args": {"type": "object", "description": "Arguments object matching the action's inputSchema (omit or {} when no parameters are needed)"}
            }),
            &["action"],
        ),
    ]
}

/// Single declarative registry of all `yi_task` actions (schema + offline replay flag co-located).
pub fn task_action_defs() -> Vec<TaskActionDef> {
    vec![
        task_action(
            "report",
            true,
            "Tell the Bot where the task is.",
            json!({
                "state": {"type": "string", "enum": ["progress", "ready", "blocked", "failed", "dropped"]},
                "summary": {"type": "string", "description": "One or two sentences"},
                "question": {"type": "string", "description": "blocked: the one concrete question for the person"},
                "options": {"type": "array", "items": {"type": "string"}, "description": "blocked: 2 to 4 short choices for the person to click (put the recommended one first)"},
                "details": {"type": "string", "description": "blocked / ready: structured findings, file:line references or option trade-offs (up to 4000 chars) preserved for the next phase or review"},
                "learned": {"type": "string", "description": "ready / blocked / failed: one reusable pitfall or convention of this repository discovered during the work (max 300 chars; omit when nothing new was learned)"},
                "links": {"type": "array", "items": {"type": "string"}},
            }),
            &["state", "summary"],
        ),
        task_action(
            "ack",
            true,
            "Confirm once before starting: the object and the expected result, in one sentence.",
            json!({"text": {"type": "string"}, "event_id": {"type": "string"}}),
            &["text"],
        ),
        task_action(
            "handback",
            true,
            "A follow-up asks for something outside this task: give it back to the Bot.",
            json!({"event_id": {"type": "string"}, "reason": {"type": "string"}}),
            &["reason"],
        ),
        task_action("read_event", false, "Full text of an event.", json!({"event_id": {"type": "string"}}), &["event_id"]),
        task_action(
            "read_thread",
            false,
            "Earlier messages of an event's conversation, page by page.",
            json!({"event_id": {"type": "string"}, "cursor": {"type": "string"}}),
            &["event_id"],
        ),
        task_action(
            "connector_kit",
            false,
            "Build a Yi Console connector (a task spawned with kind connector): write the connector SDK, the WIT interface, an \
             example connector and the author guide into a folder, as a cargo workspace to build the connector in.",
            json!({"dir": {"type": "string", "description": format!("Target folder, absolute or relative to this task's directory (default: {DEFAULT_CONNECTOR_KIT_DIR})")}}),
            &[],
        ),
        task_action(
            "sop_get",
            false,
            "Read the latest version of this task's bound SOP and its on-demand reference pages. Call this when starting a long SOP, when entering a reference stage, or after receiving `<sop-updated>`.",
            json!({
                "id": {"type": "string", "description": "Optional confirmation of this task's bound SOP id; defaults to the bound SOP"},
                "reference": {"type": "string", "description": "Optional reference slug (e.g. pr-checklist) to fetch"}
            }),
            &[],
        ),
    ]
}

/// Complete catalog of concrete `yi_task` action schemas (derived from `task_action_defs()`).
pub fn task_action_schemas() -> Vec<Value> {
    task_action_defs().into_iter().map(|d| d.schema).collect()
}

pub fn bot_action_group(name: &str) -> &'static str {
    bot_action_defs()
        .into_iter()
        .find(|d| d.name == name)
        .map(|d| d.group)
        .unwrap_or("config")
}

pub fn render_bot_action_guide(
    action: Option<&str>,
    group: Option<&str>,
    manual_topics: &[String],
) -> anyhow::Result<Value> {
    let defs = bot_action_defs();
    let act = action.map(str::trim).filter(|s| !s.is_empty());
    let grp = group.map(str::trim).filter(|s| !s.is_empty());

    if let Some(a) = act {
        if a != "all" {
            let Some(found) = defs.iter().find(|d| d.name == a) else {
                let avail: Vec<&str> = defs.iter().map(|d| d.name).collect();
                anyhow::bail!("Unknown yi_bot action `{a}`. Available actions: {}", avail.join(", "));
            };
            let schema_str = serde_json::to_string_pretty(&found.schema["inputSchema"]).unwrap_or_default();
            let desc = found.schema["description"].as_str().unwrap_or("");
            let text = format!(
                "yi_bot action `{a}` (group={})\n{desc}\n\nargs schema:\n{schema_str}\n\nCall `bot_call` with `{{\"action\":\"{a}\",\"args\":{{...}}}}`.",
                found.group
            );
            return Ok(json!({
                "action": a,
                "group": found.group,
                "description": desc,
                "inputSchema": found.schema["inputSchema"],
                "content": text,
            }));
        }
    }

    if let Some(g) = grp.filter(|g| *g != "all") {
        if !BOT_GROUPS.contains(&g) {
            anyhow::bail!("Unknown group `{g}`; valid groups: {}, all", BOT_GROUPS.join(", "));
        }
        let matching: Vec<&Value> = defs
            .iter()
            .filter(|d| d.group == g)
            .map(|d| &d.schema)
            .collect();
        let include_schema = act == Some("all");
        let mut text = format!("yi_bot group `{g}` — available actions:\n");
        for t in &matching {
            let n = t["name"].as_str().unwrap_or("");
            let d = t["description"].as_str().unwrap_or("");
            if include_schema {
                text.push_str(&format!(
                    "\n## `{n}`\n{d}\nSchema: {}\n",
                    serde_json::to_string(&t["inputSchema"]).unwrap_or_default()
                ));
            } else {
                text.push_str(&format!("- `{n}`: {d}\n"));
            }
        }
        text.push_str("\nCall `bot_guide({\"action\":\"<name>\"})` for full args schema, or `bot_call({\"action\":\"<name>\",\"args\":{...}})` to execute.");
        return Ok(json!({
            "group": g,
            "actions": matching,
            "content": text,
        }));
    }

    let mut text = String::from("`yi_bot` — grouped actions (call via `bot_call({\"action\":\"<name>\",\"args\":{...}})`):\n");
    for &g in BOT_GROUPS {
        let names: Vec<&str> = defs
            .iter()
            .filter(|d| d.group == g)
            .map(|d| d.name)
            .collect();
        text.push_str(&format!("- `{g}`: {}\n", names.join(", ")));
    }
    if !manual_topics.is_empty() {
        text.push_str(&format!(
            "\nOperational manuals (`bot_guide({{\"topic\":\"<topic>\"}})`): {}\n",
            manual_topics.join(", ")
        ));
    }
    text.push_str("\nCall `bot_guide({\"group\":\"<group>\"})` or `bot_guide({\"action\":\"<name>\"})` for schemas.");
    Ok(json!({
        "groups": BOT_GROUPS,
        "manualTopics": manual_topics,
        "content": text,
    }))
}

pub fn render_task_action_guide(action: Option<&str>) -> anyhow::Result<Value> {
    let schemas = task_action_schemas();
    let act = action.map(str::trim).filter(|s| !s.is_empty());
    if let Some(a) = act {
        if a == "all" {
            let mut text = String::from("`yi_task` — all action schemas:\n");
            for t in &schemas {
                let n = t["name"].as_str().unwrap_or("");
                let d = t["description"].as_str().unwrap_or("");
                text.push_str(&format!(
                    "\n## `{n}`\n{d}\nSchema: {}\n",
                    serde_json::to_string(&t["inputSchema"]).unwrap_or_default()
                ));
            }
            return Ok(json!({"actions": schemas, "content": text}));
        }
        let Some(found) = schemas.iter().find(|t| t["name"].as_str() == Some(a)) else {
            let avail: Vec<&str> = schemas.iter().filter_map(|t| t["name"].as_str()).collect();
            anyhow::bail!("Unknown yi_task action `{a}`. Available actions: {}", avail.join(", "));
        };
        let schema_str = serde_json::to_string_pretty(&found["inputSchema"]).unwrap_or_default();
        let desc = found["description"].as_str().unwrap_or("");
        let text = format!(
            "yi_task action `{a}`\n{desc}\n\nargs schema:\n{schema_str}\n\nCall `task_call` with `{{\"action\":\"{a}\",\"args\":{{...}}}}`."
        );
        return Ok(json!({
            "action": a,
            "description": desc,
            "inputSchema": found["inputSchema"],
            "content": text,
        }));
    }
    let mut text = String::from("`yi_task` — available actions (call via `task_call({\"action\":\"<name>\",\"args\":{...}})`):\n");
    for t in &schemas {
        let n = t["name"].as_str().unwrap_or("");
        let d = t["description"].as_str().unwrap_or("");
        text.push_str(&format!("- `{n}`: {d}\n"));
    }
    text.push_str("\nManual topics (`task_guide({\"topic\":\"<topic>\"})`): work, connector, desktop, all.\nCall `task_guide({\"action\":\"<name>\"})` for full args schema.");
    Ok(json!({
        "actions": schemas.iter().filter_map(|t| t["name"].as_str()).collect::<Vec<_>>(),
        "manualTopics": ["work", "connector", "desktop", "all"],
        "content": text,
    }))
}

fn extract_call_envelope(call_tool: &str, guide_tool: &str, raw_args: &Value, allowed_names: &[&str]) -> anyhow::Result<(String, Value)> {
    let Some(action_name) = raw_args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        anyhow::bail!(
            "Missing required `action` for `{call_tool}`. Available actions: {}. Call `{guide_tool}` for schemas.",
            allowed_names.join(", ")
        );
    };
    if !allowed_names.contains(&action_name) {
        anyhow::bail!(
            "Unknown action `{action_name}` for `{call_tool}`. Available actions: {}. Call `{guide_tool}` for schemas.",
            allowed_names.join(", ")
        );
    }
    let mut inner = match raw_args.get("args") {
        None | Some(Value::Null) => {
            let mut m = serde_json::Map::new();
            if let Some(obj) = raw_args.as_object() {
                for (k, v) in obj {
                    if !matches!(k.as_str(), "action" | "args" | "__tool_use_purpose" | "toolSummary") {
                        m.insert(k.clone(), v.clone());
                    }
                }
            }
            m
        }
        Some(Value::Object(map)) => map.clone(),
        Some(_) => anyhow::bail!("`args` for `{call_tool}` (`{action_name}`) must be a JSON object."),
    };
    inner.remove("__tool_use_purpose");
    inner.remove("toolSummary");
    Ok((action_name.to_string(), Value::Object(inner)))
}

/// Unwrap `bot_call` into `(action, inner_args)` while passing legacy direct tool names through transparently.
pub fn unwrap_bot_call(tool: &str, raw_args: Value) -> anyhow::Result<(String, Value)> {
    if tool != "bot_call" {
        return Ok((tool.to_string(), raw_args));
    }
    let defs = bot_action_defs();
    let names: Vec<&str> = defs.iter().map(|d| d.name).collect();
    extract_call_envelope("bot_call", "bot_guide", &raw_args, &names)
}

/// Unwrap `task_call` into `(action, inner_args)` while passing legacy direct tool names through transparently.
pub fn unwrap_task_call(tool: &str, raw_args: Value) -> anyhow::Result<(String, Value)> {
    if tool != "task_call" {
        return Ok((tool.to_string(), raw_args));
    }
    let defs = task_action_defs();
    let names: Vec<&str> = defs.iter().map(|d| d.name).collect();
    extract_call_envelope("task_call", "task_guide", &raw_args, &names)
}

fn sop_ref_schema() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    json!({
        "type": "array",
        "description": "Optional on-demand reference checklists or guides loaded via sop_get(id, reference)",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["slug", "content"],
            "properties": {
                "slug": s("Lowercase ASCII id ([a-z0-9_-]), e.g. pr-checklist"),
                "title": s("Short display title (optional)"),
                "when": s("When a task should fetch this reference (optional)"),
                "content": s("Markdown checklist or reference guide (max 8000 chars)"),
            },
        },
    })
}

fn sops_schema() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    json!({
        "type": "array",
        "description": "Named per-scenario Standard Operating Procedures. The whole list is replaced on change; keep the ids of existing ones",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["name", "when", "how"],
            "properties": {
                "id": s("Keep for existing SOPs; leave empty for new ones (numbered s1, s2, ...)"),
                "version": {"type": "integer", "description": "Auto-maintained monotonic SOP version (starts at 1; bumped automatically on content changes)"},
                "name": s("Short display name, at most 40 characters"),
                "when": s("When this SOP applies (event pattern, request kind, or routine)"),
                "how": s("How the task should execute (phases, repo vs worktree, tool preference)"),
                "askHuman": s("When the task MUST stop with report(blocked) + options & details to ask the owner"),
                "delivery": s("Verification & deliverable criteria checked by the Bot before letting the task reach ready"),
                "references": sop_ref_schema(),
                "enabled": {"type": "boolean", "description": "Default true"},
            },
        },
    })
}

/// JSON schema of a Bot configuration (`config::BotConfig`) as a Bot changes it. `validate` also rejects keys
/// that are not in here (`unknown_keys`), so a test keeps it in step with the struct
pub fn draft() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let strings = |d: &str| json!({"type": "array", "items": {"type": "string"}, "description": d});
    let tool = json!({"type": "string", "enum": crate::config::AI_TOOLS});
    json!({
        "type": "object",
        "description": "A Bot configuration (get_bot returns the same shape). Leave id empty for a new Bot. Connector \
                        instances to create are referenced by their ref (\"new:...\") in triggers, notify and allow. \
                        Only the fields below exist; validate rejects any other.",
        "additionalProperties": false,
        "required": ["name", "bot"],
        "properties": {
            "id": s("Empty for a new Bot; the Bot's id when changing one"),
            "name": s("Display name, at most 40 characters"),
            "enabled": {"type": "boolean", "description": "Leave false: the owner enables the Bot after reviewing it"},
            "workspaces": {
                "type": "array",
                "description": "Project directories tasks may work in (optional; tasks without a workspace run in a scratch directory)",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["host", "cwd"],
                    "properties": {
                        "host": s("Host id (list_hosts)"),
                        "cwd": s("Directory on that host, usually a git repository"),
                        "name": s("Short project name (optional)"),
                        "about": s("What this project is and when to pick it (optional)"),
                    },
                },
            },
            "bot": {
                "type": "object",
                "description": "The Bot's own always-on session",
                "additionalProperties": false,
                "required": ["host", "tool"],
                "properties": {
                    "host": s("Host id (list_hosts)"),
                    "cwd": s("Leave empty: ~/.yi-console/bots/<bot id> on that host"),
                    "tool": tool.clone(),
                    "accountId": s("Optional account profile id; omit for tool default"),
                    "model": s("Model id (list_models); omit for the tool's default"),
                    "effort": s("Reasoning effort; omit for the default"),
                    "permissionMode": s("Omit for the tool's default"),
                },
            },
            "task": {
                "type": "object",
                "description": "How tasks run",
                "additionalProperties": false,
                "properties": {
                    "tool": tool.clone(),
                    "tools": {"type": "array", "items": tool.clone(), "description": "Other tools the Bot may pick per task; say in prompt.role which suits what"},
                    "accountId": s("Optional account profile id for tasks; omit for tool default"),
                    "model": s("Model for the default tool; omit for its default"),
                    "effort": s("Reasoning effort for the default tool"),
                    "permissionMode": {"type": "string", "description": "Default bypass (tasks run unattended)"},
                    "computerUse": {"type": "boolean", "description": "Allow tasks to operate the host's desktop GUI on demand (`spawn_task.computer_use`); waits for the owner's confirmation when turned on (default false)"},
                    "maxConcurrent": {"type": "integer", "description": "Tasks running at once (default 3)"},
                    "timeoutMinutes": {"type": "integer", "description": "Per task; 0 means none (default 120)"},
                    "keepDays": {"type": "integer", "description": "Days an ended task keeps its session before it is cleaned up; 0 means forever (default 7)"},
                },
            },
            "triggers": strings("Connector instance ids or new: refs whose events the Bot handles"),
            "notify": strings("Where reminders go: \"app\" (desktop notification) and/or instance ids / new: refs with the notify capability"),
            "mcp": {
                "type": "object",
                "additionalProperties": false,
                "properties": {"bot": strings("MCP server names for the Bot session"), "task": strings("MCP server names for tasks")},
            },
            "accept": {"type": "string", "enum": ["off", "observe", "auto"], "description": "off: events are only recorded; observe (default for new Bots): the Bot decides but only records what it would do; auto: carried out"},
            "ambient": {"type": "string", "enum": ["record", "deliver"], "description": "Connector events neither addressed to the Bot nor from an allowed sender (group chatter): record (default) keeps them out of your conversation, you can still read them with read_thread; deliver brings them to you like other events"},
            "allow": {
                "type": "array",
                "description": "Senders whose explicit requests run in auto mode, per instance",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["instance"],
                    "properties": {"instance": s("Instance id or new: ref"), "ids": strings("Sender ids on that instance")},
                },
            },
            "budget": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "tasksPerDay": {"type": "integer", "description": "Tasks started per day; 0 means no limit"},
                    "tokensPerDay": {"type": "integer", "description": "Tokens per day (the Bot plus its tasks) before the owner gets one reminder; nothing is paused. 0 means no reminder"},
                },
            },
            "routines": {
                "type": "array",
                "description": "Things the Bot does on a schedule (a daily summary, a weekly check). The whole list is replaced on change; keep the ids of existing ones",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "schedule", "prompt"],
                    "properties": {
                        "id": s("Keep for existing routines; leave empty for new ones"),
                        "name": s("Short name"),
                        "schedule": s("Five-field cron in local time, e.g. \"0 9 * * 1-5\" for 09:00 on weekdays"),
                        "prompt": s("What to do on each run, in the owner's words"),
                        "sopId": {"type": ["string", "null"], "description": "Optional SOP id from `sops` to follow on each run"},
                        "enabled": {"type": "boolean", "description": "Default true"},
                    },
                },
            },
            "approval": {
                "type": "object",
                "description": "In auto mode, outgoing actions from turns the owner didn't start become drafts the owner approves (true for new Bots)",
                "additionalProperties": false,
                "properties": {
                    "reply": {"type": "boolean", "description": "Replies into conversations"},
                    "write": {"type": "boolean", "description": "Connector tool calls that change something"},
                },
            },
            "activeHours": {
                "type": ["object", "null"],
                "description": "Connector events outside these hours wait until they start (routines, task reports and the owner are not affected); null: always active",
                "additionalProperties": false,
                "required": ["start", "end"],
                "properties": {
                    "days": {"type": "array", "items": {"type": "integer"}, "description": "ISO weekdays, 1 = Monday; empty: every day"},
                    "start": s("HH:MM"),
                    "end": s("HH:MM; before start means it spans midnight"),
                },
            },
            "prompt": {
                "type": "object",
                "description": "The owner's sections of the Bot's prompt, in their language",
                "additionalProperties": false,
                "properties": {
                    "role": s("What the Bot looks after, how it decides, where it stops and asks"),
                    "communication": s("When and how it speaks to people"),
                    "delivery": s("What a finished task result must include (also given to every task)"),
                },
            },
            "sops": sops_schema(),
            "promptRevision": {"type": "integer", "description": "Keep what get_bot returned; 0 for a new Bot"},
            "compactAt": {"type": "integer", "description": "Compact the Bot session at this context percentage (default 70)"},
        },
    })
}

/// Keys in `v` that `schema` does not declare, as dotted paths (objects with `additionalProperties: false` only)
pub fn unknown_keys(schema: &Value, v: &Value, path: &str, out: &mut Vec<String>) {
    if let (Some(props), Some(obj)) = (schema["properties"].as_object(), v.as_object()) {
        for (k, x) in obj {
            let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
            match props.get(k) {
                Some(sub) => unknown_keys(sub, x, &p, out),
                None if schema["additionalProperties"] == false => out.push(p),
                None => {}
            }
        }
    }
    if let (Some(items), Some(arr)) = (schema.get("items"), v.as_array()) {
        for (i, x) in arr.iter().enumerate() {
            unknown_keys(items, x, &format!("{path}[{i}]"), out);
        }
    }
}

fn new_instances() -> Value {
    json!({
        "type": "array",
        "description": "Connector instances to create along with the change. Secret fields stay empty: the owner fills them in.",
        "items": {
            "type": "object",
            "properties": {
                "ref": {"type": "string", "description": "\"new:\" plus a short name, used in triggers / notify / allow in place of the id"},
                "connectorId": {"type": "string"},
                "name": {"type": "string"},
                "config": {"type": "object", "description": "Values for the connector's config schema, secrets left out"},
            },
            "required": ["ref", "connectorId", "config"],
        },
    })
}

/// Files of the connector kit (the task tool `connector_kit`): a cargo workspace with the SDK and an example, relative path → content
pub fn connector_kit() -> Vec<(&'static str, String)> {
    let example = include_str!("../../../connectors/testkit/Cargo.toml")
        .replace("name = \"yi-connector-testkit\"", "name = \"yi-connector-example\"")
        .replace(
            "Yi Console connector used by the end-to-end tests: talks to a local mock server and exercises the sandbox",
            "Example connector: polls a chat server, replies, offers tools",
        );
    vec![
        (
            "Cargo.toml",
            "# Yi Console connector kit. Build a connector: cargo build --release --target wasm32-wasip2 -p <crate>\n\
             # (once: rustup target add wasm32-wasip2). Add new connectors to `members`.\n\
             [workspace]\nresolver = \"2\"\nmembers = [\"sdk\", \"example\"]\n\n\
             [workspace.package]\nversion = \"0.1.0\"\nedition = \"2021\"\nlicense = \"MIT\"\n\n\
             [workspace.dependencies]\nyi-connector = { path = \"sdk\" }\n\
             wit-bindgen = { version = \"0.63\", default-features = false, features = [\"macros\", \"realloc\", \"std\", \"bitflags\"] }\n\
             serde = { version = \"1\", features = [\"derive\"] }\nserde_json = \"1\"\n\n\
             [profile.release]\nopt-level = \"s\"\nlto = true\nstrip = true\ncodegen-units = 1\n"
                .to_string(),
        ),
        ("GUIDE.md", include_str!("../../../docs/connectors.en.md").to_string()),
        ("wit/yi-connector.wit", include_str!("../../../connectors/wit/yi-connector.wit").to_string()),
        ("sdk/Cargo.toml", include_str!("../../../connectors/sdk/Cargo.toml").to_string()),
        ("sdk/src/lib.rs", include_str!("../../../connectors/sdk/src/lib.rs").to_string()),
        ("example/Cargo.toml", example),
        ("example/connector.json", include_str!("../../../connectors/testkit/connector.json").replace("\"testkit\"", "\"example\"")),
        ("example/prompt.md", include_str!("../../../connectors/testkit/prompt.md").to_string()),
        ("example/src/lib.rs", include_str!("../../../connectors/testkit/src/lib.rs").to_string()),
    ]
}

/// Offline fallback responses for task tools while the desktop app is disconnected.
/// Write/reporting tools carry `OFFLINE_MARK` so `catch_up` replays them; read-only SOP/guide snapshots do NOT.
/// Keys cover both 2-tool `task_call:<action>` and legacy direct `<action>` names.
pub fn task_offline(sop: Option<&crate::config::Sop>) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for def in task_action_defs().into_iter().filter(|d| d.offline_replay) {
        let msg = format!("Recorded; the Bot will handle it when the desktop app is back. {OFFLINE_MARK}");
        map.insert(def.name.to_string(), msg.clone());
        map.insert(format!("task_call:{}", def.name), msg);
    }
    let mut offline_guide = String::new();
    if let Ok(action_dir) = render_task_action_guide(None) {
        if let Some(c) = action_dir["content"].as_str() {
            offline_guide.push_str(c);
            offline_guide.push_str("\n\n");
        }
    }
    if let Ok(guide) = crate::guides::render_task_guide("all") {
        if let Some(content) = guide["content"].as_str() {
            offline_guide.push_str(content);
        }
    }
    if !offline_guide.is_empty() {
        map.insert(
            "task_guide".into(),
            format!("[Offline cached task manual — desktop app offline]\n\n{offline_guide}"),
        );
    }
    if let Some(s) = sop.filter(|s| s.enabled) {
        let snap = offline_sop_snapshot(s);
        map.insert("sop_get".into(), snap.clone());
        map.insert("task_call:sop_get".into(), snap);
    }
    map
}

fn offline_sop_snapshot(s: &crate::config::Sop) -> String {
    const MAX_SNAPSHOT_CHARS: usize = 32_000;
    let ver = s.version.max(1);
    let mut refs_json = Vec::new();
    let mut omitted = Vec::new();
    let build = |refs: &[Value], omitted: &[&str]| {
        let mut obj = json!({
            "offlineSnapshot": true,
            "note": format!("Desktop app is offline; returning the cached v{ver} SOP snapshot synced with this task."),
            "id": s.id,
            "name": s.name,
            "version": ver,
            "enabled": s.enabled,
            "when": s.when,
            "how": s.how,
            "askHuman": s.ask_human,
            "delivery": s.delivery,
            "references": refs,
        });
        if !omitted.is_empty() {
            obj["omittedReferences"] = json!(omitted);
        }
        obj.to_string()
    };
    for (idx, r) in s.references.iter().enumerate() {
        let cand = json!({
            "slug": r.slug,
            "title": r.title,
            "when": r.when,
            "content": r.content,
        });
        refs_json.push(cand);
        if build(&refs_json, &[]).chars().count() > MAX_SNAPSHOT_CHARS {
            refs_json.pop();
            for rest in &s.references[idx..] {
                omitted.push(rest.slug.as_str());
            }
            break;
        }
    }
    build(&refs_json, &omitted)
}

pub fn task_client_mcp(client_id: &str, sop: Option<&crate::config::Sop>) -> Value {
    json!({
        "name": TASK_SERVER,
        "clientId": client_id,
        "tools": task_tools(),
        "offline": task_offline(sop),
    })
}

pub fn client_mcp(server: &str, client_id: &str) -> Value {
    match server {
        BOT_SERVER => json!({"name": server, "clientId": client_id, "tools": bot_tools(), "offline": BTreeMap::<String, String>::new()}),
        _ => task_client_mcp(client_id, None),
    }
}

/// The name an AI tool records for an MCP tool call, back to (server, tool): Claude `mcp__yi_task__report`,
/// Codex and ACP tools `yi_task.report`, `yi_task/report` or `yi_task__report`
pub fn parse_call_name(name: &str) -> Option<(&str, &str)> {
    let n = name
        .strip_prefix("mcp__")
        .or_else(|| name.strip_prefix("mcp_"))
        .unwrap_or(name);
    for server in [BOT_SERVER, TASK_SERVER] {
        if let Some(rest) = n.strip_prefix(server) {
            let tool = rest.trim_start_matches(['.', '/', '_', ':']);
            if !tool.is_empty() && rest.len() > tool.len() {
                return Some((server, tool));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_from_every_ai_tool() {
        assert_eq!(parse_call_name("mcp__yi_task__report"), Some(("yi_task", "report")));
        assert_eq!(parse_call_name("mcp_yi_task_task_call"), Some(("yi_task", "task_call")));
        assert_eq!(parse_call_name("yi_task.report"), Some(("yi_task", "report")));
        assert_eq!(parse_call_name("yi_bot/spawn_task"), Some(("yi_bot", "spawn_task")));
        assert_eq!(parse_call_name("Bash"), None);
        assert_eq!(parse_call_name("yi_task"), None);
    }

    #[test]
    fn only_task_reports_are_accepted_offline() {
        let v = client_mcp(TASK_SERVER, "c");
        assert!(v["offline"]["report"].as_str().unwrap().contains(OFFLINE_MARK));
        assert!(v["offline"].get("read_event").is_none());
        // Read-only cached task manual must NOT carry OFFLINE_MARK (no replay needed when reconnecting)
        let tg = v["offline"]["task_guide"].as_str().unwrap();
        assert!(!tg.contains(OFFLINE_MARK));
        assert!(tg.contains("Windows"));
        assert!(v["offline"].get("sop_get").is_none());
        assert!(client_mcp(BOT_SERVER, "c")["offline"].as_object().unwrap().is_empty());
    }

    #[test]
    fn task_client_mcp_caches_offline_sop_snapshot_and_truncates_oversized_refs() {
        let sop = crate::config::Sop {
            id: "s1".into(),
            version: 3,
            name: "Fix Bug".into(),
            when: "bug".into(),
            how: "inspect root cause".into(),
            ask_human: "ask before delete".into(),
            delivery: "include test results".into(),
            enabled: true,
            references: vec![
                crate::config::SopRef {
                    slug: "small".into(),
                    title: "Small".into(),
                    when: "always".into(),
                    content: "short checklist".into(),
                },
                crate::config::SopRef {
                    slug: "huge".into(),
                    title: "Huge".into(),
                    when: "rare".into(),
                    content: "x".repeat(40_000),
                },
            ],
        };
        let enabled = task_client_mcp("c", Some(&sop));
        let raw_snap = enabled["offline"]["sop_get"].as_str().unwrap();
        assert!(!raw_snap.contains(OFFLINE_MARK));
        let snap: Value = serde_json::from_str(raw_snap).unwrap();
        assert_eq!(snap["offlineSnapshot"], true);
        assert_eq!(snap["id"], "s1");
        assert_eq!(snap["version"], 3);
        assert_eq!(snap["how"], "inspect root cause");
        assert_eq!(snap["references"].as_array().unwrap().len(), 1);
        assert_eq!(snap["references"][0]["slug"], "small");
        assert_eq!(snap["omittedReferences"], json!(["huge"]));

        // Disabled SOP must not leak into offline snapshot
        let mut disabled_sop = sop.clone();
        disabled_sop.enabled = false;
        let disabled = task_client_mcp("c", Some(&disabled_sop));
        assert!(disabled["offline"].get("sop_get").is_none());
    }

    #[test]
    fn bots_change_their_config_but_only_propose_connectors() {
        let names = |v: Vec<Value>| v.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        // Top-level MCP surface is strictly 2 progressive tools per server
        assert_eq!(names(bot_tools()), vec!["bot_guide", "bot_call"]);
        assert_eq!(names(task_tools()), vec!["task_guide", "task_call"]);

        let bot = names(bot_action_schemas());
        assert!(["get_config", "update_config", "propose_connector", "accept_ready", "memory_list", "memory_save", "memory_delete", "sop_get"]
            .iter()
            .all(|n| bot.iter().any(|b| b == n)));
        assert!(SETUP_TOOLS.iter().all(|n| bot.iter().any(|b| b == n)));
        assert!(!bot.iter().any(|n| n.contains("install") || n == "connector_kit" || (n.contains("delete") && n != "memory_delete")));
        // memory_save must never accept `source` from the model (engine derives it)
        let mem_save = bot_action_schemas().into_iter().find(|t| t["name"] == "memory_save").unwrap();
        assert!(mem_save["inputSchema"]["properties"].get("source").is_none());
        // Building a connector and reading SOPs are task actions
        assert!(["connector_kit", "sop_get", "report"].iter().all(|n| names(task_action_schemas()).iter().any(|b| b == n)));

        // Action-aware offline keys exist alongside legacy keys
        let offline = client_mcp(TASK_SERVER, "c");
        assert!(offline["offline"]["task_call:report"].as_str().unwrap().contains(OFFLINE_MARK));
        assert!(offline["offline"]["task_call:ack"].as_str().unwrap().contains(OFFLINE_MARK));
        // Unwrapping bot_call / task_call supports nested args and flat fallback
        let (act, args) = unwrap_bot_call("bot_call", json!({"action": "list_tasks", "active_only": false})).unwrap();
        assert_eq!(act, "list_tasks");
        assert_eq!(args, json!({"active_only": false}));
        let (tact, targs) = unwrap_task_call("task_call", json!({"action": "report", "args": {"state": "ready", "summary": "ok"}})).unwrap();
        assert_eq!(tact, "report");
        assert_eq!(targs["state"], "ready");
    }

    #[test]
    fn the_draft_schema_covers_every_config_field() {
        // Every field filled, so serialization shows them all
        let mut c: crate::config::BotConfig = serde_json::from_value(json!({
            "name": "x",
            "workspaces": [{"host": "local", "cwd": "/repo", "name": "a", "about": "desc"}],
            "bot": {"host": "local", "tool": "claude", "accountId": "acc1", "model": "m", "effort": "high", "permissionMode": "default"},
            "task": {"tools": ["codex"], "accountId": "acc2", "model": "m", "effort": "high", "computerUse": true},
            "allow": [{"instance": "i", "ids": ["a"]}],
            "mcp": {"bot": ["a"], "task": ["b"]},
            "sops": [{"id": "s1", "version": 2, "name": "Fix bug", "when": "bug", "how": "repo then worktree", "askHuman": "plan", "delivery": "tests", "references": [{"slug": "pr-checklist", "title": "PR", "when": "before ready", "content": "- test"}]}],
            "routines": [{"name": "r", "schedule": "0 9 * * *", "prompt": "p", "sopId": "s1"}],
            "activeHours": {"days": [1], "start": "09:00", "end": "18:00"},
        }))
        .unwrap();
        c.normalize();
        let full = serde_json::to_value(&c).unwrap();
        let mut unknown = vec![];
        unknown_keys(&draft(), &full, "", &mut unknown);
        assert!(unknown.is_empty(), "missing from tools::draft(): {unknown:?}");
        // Guesses an AI made in practice are named
        let guess = json!({"name": "x", "host": "local", "role": "r", "bot": {"host": "local", "tool": "claude", "workdir": "/x"}, "workspaces": [{"host": "local", "cwd": "/r", "dir": "/r"}]});
        let mut unknown = vec![];
        unknown_keys(&draft(), &guess, "", &mut unknown);
        assert_eq!(unknown, ["bot.workdir", "host", "role", "workspaces[0].dir"]);
    }

    #[test]
    fn bot_and_task_registries_have_unique_names_and_valid_groups() {
        let mut seen_bot = std::collections::HashSet::new();
        for def in bot_action_defs() {
            assert!(seen_bot.insert(def.name), "duplicate yi_bot action {}", def.name);
            assert!(BOT_GROUPS.contains(&def.group), "invalid group {} for {}", def.group, def.name);
            assert_eq!(def.schema["name"], def.name);
            assert_eq!(bot_action_group(def.name), def.group);
        }
        let mut seen_task = std::collections::HashSet::new();
        let offline = task_offline(None);
        for def in task_action_defs() {
            assert!(seen_task.insert(def.name), "duplicate yi_task action {}", def.name);
            assert_eq!(def.schema["name"], def.name);
            if def.offline_replay {
                assert!(offline.contains_key(def.name), "missing legacy offline key for {}", def.name);
                assert!(
                    offline.contains_key(&format!("task_call:{}", def.name)),
                    "missing task_call offline key for {}",
                    def.name
                );
            }
        }
    }

    #[test]
    fn connector_kit_is_a_workspace_of_its_own() {
        let kit = connector_kit();
        let get = |p: &str| kit.iter().find(|(k, _)| *k == p).map(|(_, v)| v.clone()).unwrap();
        assert!(get("Cargo.toml").contains("members = [\"sdk\", \"example\"]"));
        assert!(get("example/Cargo.toml").contains("name = \"yi-connector-example\""));
        assert!(get("example/connector.json").contains("\"id\": \"example\""));
        // The SDK finds the WIT next to it, as in the repository
        assert!(get("sdk/src/lib.rs").contains("path: \"../wit\""));
        assert!(get("wit/yi-connector.wit").contains("package yi:connector"));
    }
}
