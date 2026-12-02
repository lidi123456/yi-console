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
                    "Bot 会话中的主机个人记忆为只读，请使用 Bot 自身的记忆工具".into()
                } else {
                    "Bot 会话仅允许通过 yi_console 只读访问个人长期记忆，其他系统域请使用 yi_bot / yi_task".into()
                }
            }
            ActionRoles::REVIEW => match domain {
                "memory" => "代码审阅侧聊为只读模式，不允许修改长期记忆".into(),
                "session" => "代码审阅侧聊为只读模式，仅支持 session.info / session.list_related / session.read".into(),
                "review" => "审阅侧聊内仅支持 review.scope / review.diff / review.submit_findings".into(),
                "worktree" => "代码审阅侧聊为只读模式，不允许操作 Worktree".into(),
                _ => format!("代码审阅侧聊不支持操作：{domain}.{}", action.name),
            },
            ActionRoles::SIDE => match domain {
                "session" => "侧聊中不允许嵌套创建或转交新会话".into(),
                "review" => "普通侧聊中不支持发起或管理代码审阅".into(),
                "worktree" => "侧聊中不允许修改或创建 Worktree".into(),
                _ => format!("侧聊不支持操作：{domain}.{}", action.name),
            },
            _ => {
                if domain == "review" && action.roles.contains(ActionRoles::REVIEW) {
                    "review.scope / review.diff / review.submit_findings 仅在代码审阅侧聊内可用".into()
                } else {
                    format!("当前会话不支持操作：{domain}.{}", action.name)
                }
            }
        });
    }

    // 2. Dynamic host settings & permission mode guards
    if domain == "memory" {
        if !settings.memory.enabled {
            return Err("这台主机已关闭个人长期记忆功能".into());
        }
        if action.access != ActionAccess::ReadOnly {
            if is_plan {
                return Err("当前是只读规划模式，不允许修改或删除长期记忆".into());
            }
            if settings.memory.normalized_policy() == "readonly" {
                return Err("这台主机已将个人长期记忆设为只读模式".into());
            }
        }
        return Ok(());
    }

    if domain == "session" && action.name == "rename" && !crate::gitops::effective_allow_ai_session_rename(settings) {
        return Err("已在主机设置中禁用 AI 通过 MCP 修改会话名与分支名".into());
    }

    if is_plan && matches!(action.access, ActionAccess::ScopedWrite | ActionAccess::Confirm) {
        return Err(match domain {
            "session" => "当前是只读规划模式，不允许执行此会话写入操作".into(),
            "review" => "当前是只读规划模式，不允许发起或修改代码审阅".into(),
            "worktree" => "当前是只读规划模式，不允许修改 Worktree".into(),
            _ => format!("当前是只读规划模式，不允许执行写入操作：{domain}.{}", action.name),
        });
    }

    Ok(())
}
