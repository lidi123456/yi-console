//! Declarative Yi Console internal slash command registry (`/<name> ...`).
//!
//! Adding a new internal prompt-macro command only requires registering one entry in `COMMANDS`:
//! - Permissions automatically reuse `capabilities::policy::action_allowed` via `(required_domain, required_action)`.
//! - Discovery dynamically merges into `session.commands` output at exit (never cached in `hub.tool_commands`).
//! - Delivery intercepts in `hub/deliver.rs` (Structured mode only), validates before queueing, and expands
//!   into a unified `<yi-cmd name="...">...</yi-cmd>` envelope while persisting the user's clean original message.

use crate::capabilities::policy::action_allowed;
use crate::capabilities::CallerContext;
use crate::console_mcp::CONSOLE_SPEC;
use crate::hub::Hub;
use std::path::PathBuf;
use yi_proto::{SessionInfo, SessionMode, SlashCommand};

pub struct ConsoleSlashCommand {
    pub name: &'static str,
    pub hint: &'static str,
    pub description: &'static str,
    pub required_domain: &'static str,
    pub required_action: &'static str,
    pub expand: fn(&SessionInfo, &str) -> String,
}

/// All registered Yi Console internal slash commands.
/// Keep names distinct from common native CLI slash commands (e.g. `compact`, `clear`, `review`, `agents`, `swarm`).
pub static COMMANDS: &[ConsoleSlashCommand] = &[ConsoleSlashCommand {
    name: "subagent",
    hint: "<task>",
    description: "Delegate task to Yi Console managed subagent Worker(s)",
    required_domain: "collab",
    required_action: "spawn",
    expand: expand_subagent,
}];

/// Match a leading `/<command>` against `COMMANDS` (case-insensitive, word-bounded so paths like
/// `/subagent/foo` or unrelated commands like `/subagents` never match).
pub fn match_command(text: &str) -> Option<(&'static ConsoleSlashCommand, &str)> {
    let trimmed = text.trim_start();
    let after_slash = trimmed.strip_prefix('/')?;
    let end = after_slash
        .find(|c: char| c.is_whitespace())
        .unwrap_or(after_slash.len());
    let token = &after_slash[..end];
    if token.is_empty() || token.contains('/') {
        return None;
    }
    let cmd = COMMANDS
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(token))?;
    let body = after_slash[end..].trim_start();
    Some((cmd, body))
}

/// Check live authorization for executing `cmd` in `info` (Structured mode + MCP + live `action_allowed`).
pub fn authorize_command(
    hub: &Hub,
    info: &SessionInfo,
    cmd: &ConsoleSlashCommand,
) -> Result<(), String> {
    if info.mode != SessionMode::Structured {
        return Err("Internal Yi Console slash commands are only available in chat mode".into());
    }
    if !hub.session_supports_mcp(info) {
        return Err("Current AI agent does not have yi_console MCP enabled".into());
    }
    let Some((dom, act)) = CONSOLE_SPEC.find_action(Some(cmd.required_domain), cmd.required_action)
    else {
        return Err(format!(
            "Underlying console action `{}.{}` is unavailable",
            cmd.required_domain, cmd.required_action
        ));
    };
    let settings = hub.settings.read().unwrap().clone();
    let caller = CallerContext::from_session(
        info.clone(),
        PathBuf::from(&info.cwd),
        false,
        "slash-cmd".to_string(),
    );
    action_allowed(hub, &caller, &settings, dom.name, act)
}

/// Compute dynamically authorized Yi Console slash commands for `info` (never persisted into shared caches).
pub fn available_commands_for_session(hub: &Hub, info: &SessionInfo) -> Vec<SlashCommand> {
    if info.mode != SessionMode::Structured || !hub.session_supports_mcp(info) {
        return Vec::new();
    }
    COMMANDS
        .iter()
        .filter(|cmd| authorize_command(hub, info, cmd).is_ok())
        .map(|cmd| SlashCommand {
            name: cmd.name.to_string(),
            description: cmd.description.to_string(),
            hint: cmd.hint.to_string(),
            kind: Some("console".to_string()),
            display_name: None,
            scope: Some("yi-console".to_string()),
        })
        .collect()
}

/// Returns true when `name` collides (case-insensitively) with any registered Yi Console internal slash command.
pub fn is_reserved_command_name(name: &str) -> bool {
    COMMANDS.iter().any(|c| c.name.eq_ignore_ascii_case(name))
}

/// Merge dynamically authorized `console_cmds` into a Structured chat slash command list without
/// polluting shared caches. Always removes base entries colliding with reserved internal console
/// command names (even when currently unauthorized, e.g. in `plan` mode or non-MCP agents) so
/// menus never surface entries that delivery will unconditionally intercept and reject.
pub fn merge_console_commands(
    mut base: Vec<SlashCommand>,
    console_cmds: Vec<SlashCommand>,
) -> Vec<SlashCommand> {
    base.retain(|existing| {
        !is_reserved_command_name(&existing.name)
            && !console_cmds
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&existing.name))
    });
    if console_cmds.is_empty() {
        return base;
    }
    let mut out = console_cmds;
    out.extend(base);
    out
}

/// Expand a matched and authorized internal slash command into its `<yi-cmd name="...">` prompt text.
pub fn expand_command(info: &SessionInfo, cmd: &ConsoleSlashCommand, body: &str) -> String {
    (cmd.expand)(info, body)
}

fn find_open_tag_end(tail: &str) -> Option<usize> {
    let mut in_quote = false;
    for (idx, b) in tail.bytes().enumerate() {
        if b == b'"' {
            in_quote = !in_quote;
        } else if b == b'>' && !in_quote {
            return Some(idx);
        }
    }
    None
}

/// Strip `<yi-context ...>...</yi-context>` blocks purely to detect whether the user supplied prose
/// alongside attached context pills.
fn has_prose_outside_context(body: &str) -> bool {
    let mut rest = body;
    let mut prose = String::new();
    while let Some(start) = rest.find("<yi-context") {
        prose.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(gt) = find_open_tag_end(tail) else {
            prose.push_str(tail);
            break;
        };
        let header = &tail[1..gt];
        let tag_name = header.split_whitespace().next().unwrap_or("yi-context");
        let close = format!("</{tag_name}>");
        let after_open = &tail[gt + 1..];
        if let Some(end) = after_open.find(&close) {
            rest = &after_open[end + close.len()..];
        } else {
            prose.push_str(tail);
            break;
        }
    }
    prose.push_str(rest);
    !prose.trim().is_empty()
}

fn expand_subagent(info: &SessionInfo, body: &str) -> String {
    let current_agent = info.session_kind_str();
    let trimmed = body.trim();
    let user_part = if trimmed.is_empty() {
        "Based on our conversation so far, break down the pending work and delegate it to Yi Console subagent Worker(s), wait for their completion, and report back.".to_string()
    } else if !has_prose_outside_context(trimmed) {
        format!(
            "Based on the attached context and our conversation, delegate this task to Yi Console subagent Worker(s), wait for their completion, and report back.\n\n{trimmed}"
        )
    } else {
        trimmed.to_string()
    };
    format!(
        "<yi-cmd name=\"subagent\">\n\
         The user explicitly invoked Yi Console's `/subagent` command.\n\
         You MUST fulfill this request by spawning Yi Console managed Worker(s) via `yi_console` (`spawn_subagent`, or `yi_call({{\"action\":\"collab.spawn\",...}})`) instead of built-in CLI subagent tools (do NOT call Agent, Task, invoke_subagent, or spawn_agent).\n\
         - Current session agent: `{current_agent}` (omit `agent` to use it, or call `yi_call({{\"action\":\"host.agents\"}})` first if another agent is requested).\n\
         - Use `workspaceMode: \"worktree\"` (with `workspaceSource: \"working_tree\"` when uncommitted edits matter) if Workers edit files concurrently or you need `collab.diff` / `collab.apply`.\n\
         - Omit `permissionMode` to inherit the parent ceiling; avoid `readOnly: true` unless native `plan` mode is explicitly requested.\n\
         - Keep `notifyParent: false` when coordinating in this turn, and wait via `wait_subagent` (`runId`, `cursor` from previous response, `waitFor: \"all\"`).\n\
         - For follow-ups or applying changes, use `yi_call` with `collab.status`, `collab.diff`, `collab.apply`, `collab.send`, or `collab.reply`.\n\
         </yi-cmd>\n\n\
         {user_part}"
    )
}
