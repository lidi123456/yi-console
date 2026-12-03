//! Unified role & mode policy evaluation for `yi_console`.
//!
//! Role visibility (`ActionDef.roles`) is the single source of truth shared across:
//! - `yi_guide` progressive discovery filtering
//! - `yi_call` gateway authorization
//! - `adapters/review_guard.rs` permission-layer enforcement (`is_review_readonly_action`)

use super::CONSOLE_SPEC;
use crate::mcp_domain::{ActionAccess, ActionDef, ActionRoles};
use yi_proto::{DaemonSettings, SessionInfo};

/// Classify a session into its single `ActionRoles` flag.
pub fn caller_role(caller: &SessionInfo) -> ActionRoles {
    if caller.bot.is_some() {
        ActionRoles::BOT
    } else if caller.review.is_some() {
        ActionRoles::REVIEW
    } else if caller.side_chat {
        ActionRoles::SIDE
    } else {
        ActionRoles::MAIN
    }
}

/// Actions allowed inside a strictly read-only code review side chat (`adapters/review_guard.rs`).
/// Derived directly from `CONSOLE_SPEC` (`ActionRoles::REVIEW`) so the permission guard and the
/// gateway can never drift out of sync.
pub fn is_review_readonly_action(action: &str) -> bool {
    CONSOLE_SPEC
        .find_action(None, action)
        .is_some_and(|(_, act)| act.roles.contains(ActionRoles::REVIEW))
}

/// Evaluate whether `caller` is permitted to discover and call `domain.action` under current settings/mode.
pub fn action_allowed(
    caller: &SessionInfo,
    settings: &DaemonSettings,
    domain: &str,
    action: &ActionDef,
) -> Result<(), String> {
    let role = caller_role(caller);
    let is_plan = caller.permission_mode.as_deref() == Some("plan");

    // 1. Static role check derived from `ActionDef.roles`
    if !action.roles.contains(role) {
        return Err(match role {
            ActionRoles::BOT => {
                if domain == "memory" {
                    "Host personal memory is read-only in Bot sessions; use the Bot's own memory tools instead".into()
                } else {
                    "Bot sessions can only access personal long-term memory in read-only mode via yi_console; use yi_bot / yi_task for other system domains".into()
                }
            }
            ActionRoles::REVIEW => match domain {
                "memory" => "Code review side chats are read-only and cannot modify long-term memories".into(),
                "session" => "Code review side chats are read-only and only support session.info / session.list_related / session.read".into(),
                "review" => "Review side chats only support review.scope / review.diff / review.submit_findings".into(),
                "worktree" => "Code review side chats are read-only and cannot operate on worktrees".into(),
                _ => format!("Code review side chats do not support action: {domain}.{}", action.name),
            },
            ActionRoles::SIDE => match domain {
                "session" => "Side chats cannot create nested sessions or hand off sessions".into(),
                "review" => "Regular side chats cannot start or manage code reviews".into(),
                "worktree" => "Side chats cannot modify or create worktrees".into(),
                _ => format!("Side chats do not support action: {domain}.{}", action.name),
            },
            _ => {
                if domain == "review" && action.roles.contains(ActionRoles::REVIEW) {
                    "review.scope / review.diff / review.submit_findings are only available inside code review side chats".into()
                } else {
                    format!("Current session does not support action: {domain}.{}", action.name)
                }
            }
        });
    }

    // 2. Dynamic host settings & permission mode guards
    if domain == "memory" {
        if !settings.memory.enabled {
            return Err("Personal long-term memory is disabled on this host".into());
        }
        if action.access != ActionAccess::ReadOnly {
            if is_plan {
                return Err("Cannot modify or delete long-term memories in read-only plan mode".into());
            }
            if settings.memory.normalized_policy() == "readonly" {
                return Err("Personal long-term memory is set to read-only on this host".into());
            }
        }
        return Ok(());
    }

    if domain == "session" && action.name == "rename" && !crate::gitops::effective_allow_ai_session_rename(settings) {
        return Err("AI session title renaming via MCP is disabled in host settings".into());
    }

    if domain == "worktree" && action.name == "rename" {
        if !crate::gitops::effective_allow_ai_worktree_rename(settings) {
            return Err("AI worktree branch renaming via MCP is disabled in host settings".into());
        }
        match caller.worktree.as_ref() {
            None => {
                return Err(
                    "Session is not in a managed Git worktree; branch renaming is only available inside an isolated managed worktree".into(),
                );
            }
            Some(wt) if wt.attached => {
                return Err(
                    "Session is attached to an existing external worktree; its branch cannot be renamed via MCP".into(),
                );
            }
            Some(_) => {}
        }
    }

    if is_plan && matches!(action.access, ActionAccess::ScopedWrite | ActionAccess::Confirm) {
        return Err(match domain {
            "session" => "This session write action is not allowed in read-only plan mode".into(),
            "review" => "Cannot start or modify code reviews in read-only plan mode".into(),
            "worktree" => "Cannot modify worktrees in read-only plan mode".into(),
            _ => format!("Write action is not allowed in read-only plan mode: {domain}.{}", action.name),
        });
    }

    Ok(())
}
