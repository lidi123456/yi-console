//! Unified authorization & workspace-boundary policy across in-session `yi_console` callers
//! and standalone local external MCP clients (`yi-agentd mcp`).
//!
//! Host `DaemonSettings.console_mcp` is the sole authority for external permissions; client flags
//! (`--tier`, `--cwd`, `--client-name`) are clamped against host policy.

use super::caller::{CallerContext, ExternalCaller, ExternalConnectHint, PrincipalIdentity};
use crate::hub::Hub;
use crate::mcp_domain::{ActionAccess, ActionDef, ActionRoles, ExternalPolicy};
use std::path::{Component, Path, PathBuf};
use yi_proto::{DaemonSettings, ExternalMcpTier, SessionInfo, ToolKind};

/// Classify an in-session caller into its `ActionRoles` bit.
pub fn session_role(caller: &SessionInfo) -> ActionRoles {
    if caller.bot.is_some() {
        ActionRoles::BOT
    } else if caller.review.is_some() {
        ActionRoles::REVIEW
    } else if caller.collab.is_some() {
        ActionRoles::WORKER
    } else if caller.side_chat {
        ActionRoles::SIDE
    } else {
        ActionRoles::MAIN
    }
}

/// Numeric ordering for permission modes (`plan < default < acceptEdits < auto < bypass`).
pub fn perm_rank(mode: &str) -> Option<u8> {
    match mode.trim() {
        "plan" => Some(0),
        "default" => Some(1),
        "acceptEdits" => Some(2),
        "auto" => Some(3),
        "bypass" => Some(4),
        _ => None,
    }
}

/// Unified ContextAccessPolicy for collaboration Worker sessions.
/// Returns `Some(allowed)` when `caller` is a collab Worker; returns `None` for non-Worker sessions.
pub fn worker_can_read_session(caller: &SessionInfo, target: &SessionInfo) -> Option<bool> {
    let collab = caller.collab.as_ref()?;
    if caller.id == target.id {
        return Some(true);
    }
    if target.bot.is_some() {
        return Some(false);
    }
    let is_parent = caller
        .parent_id
        .as_deref()
        .is_some_and(|pid| pid == target.id.as_str());
    // Siblings are strictly scoped to the same collaboration Run (never other Runs sharing a Hub
    // or unrelated side chats / code reviews on the same parent session).
    let is_sibling = target
        .collab
        .as_ref()
        .is_some_and(|tc| tc.run_id == collab.run_id);
    Some(match collab.read_scope {
        yi_proto::CollabReadScope::None => false,
        yi_proto::CollabReadScope::Parent => is_parent,
        yi_proto::CollabReadScope::Siblings => is_sibling,
        yi_proto::CollabReadScope::Family => is_parent || is_sibling,
    })
}

/// True when a session is allowed to receive automatic parent context injection (native fork or side digest).
pub fn allows_parent_context_injection(info: &SessionInfo) -> bool {
    match info.collab.as_ref() {
        None => true,
        Some(c) => matches!(
            c.read_scope,
            yi_proto::CollabReadScope::Parent | yi_proto::CollabReadScope::Family
        ),
    }
}

/// Validate a lowercase principal slug `[a-z0-9_-]{1,64}`.
pub fn is_valid_principal_slug(slug: &str) -> bool {
    let s = slug.trim();
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Normalize a client-supplied principal slug or derive a deterministic default slug.
fn resolve_principal_slug(hint: &ExternalConnectHint) -> Result<String, String> {
    if let Some(raw) = hint.principal_slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw.to_ascii_lowercase();
        if !is_valid_principal_slug(&lower) {
            return Err(format!(
                "Invalid external principal ID `{raw}` (expected lowercase letters, digits, '-' or '_', 1..=64 chars)"
            ));
        }
        return Ok(lower);
    }
    if let Some(name) = hint.client_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let slug: String = name
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .take(48)
            .collect();
        let trimmed = slug.trim_matches('-').to_string();
        if !trimmed.is_empty() && is_valid_principal_slug(&trimmed) {
            return Ok(trimmed);
        }
    }
    Ok("local-stdio".to_string())
}

/// Resolve and clamp an external MCP caller against live host `DaemonSettings`.
pub fn resolve_external_caller(
    hub: &Hub,
    settings: &DaemonSettings,
    hint: &ExternalConnectHint,
) -> Result<ExternalCaller, String> {
    let ext_cfg = &settings.console_mcp.external;
    if !ext_cfg.enabled {
        return Err("External MCP server is disabled in Yi Console host settings".into());
    }

    let slug = resolve_principal_slug(hint)?;
    let principal_id = format!("ext:{slug}");
    let registered_entry = ext_cfg.principals.iter().find(|p| p.id == slug);

    let (registered, max_tier, raw_roots, max_worker_perm, display_name) = match registered_entry {
        Some(p) => {
            if !p.enabled {
                return Err(format!(
                    "External MCP principal `{slug}` is disabled in Yi Console host settings"
                ));
            }
            let roots = if p.allowed_roots.is_empty() {
                ext_cfg.allowed_roots.clone()
            } else {
                p.allowed_roots.clone()
            };
            let name = (!p.name.trim().is_empty())
                .then(|| p.name.clone())
                .or_else(|| hint.client_name.clone());
            (true, p.max_tier, roots, p.max_worker_permission_mode.clone(), name)
        }
        None => {
            if !ext_cfg.allow_unregistered_stdio {
                return Err(format!(
                    "External MCP principal `{slug}` is not registered and unregistered local stdio clients are disabled in host settings"
                ));
            }
            (
                false,
                ext_cfg.max_stdio_tier,
                ext_cfg.allowed_roots.clone(),
                None,
                hint.client_name.clone(),
            )
        }
    };

    let default_for_principal = if registered { max_tier } else { ext_cfg.default_tier };
    let requested = hint.requested_tier.unwrap_or(default_for_principal);
    let effective_tier = requested.min(max_tier);

    let allowed_roots: Vec<PathBuf> = raw_roots
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| canonicalize_best_effort(Path::new(s)))
        .collect();

    let mut caller = ExternalCaller {
        identity: PrincipalIdentity {
            principal_id,
            connection_id: hint.connection_id.clone(),
            client_name: display_name,
        },
        registered,
        tier: effective_tier,
        allowed_roots,
        default_cwd: None,
        anchor_session_id: None,
        allowed_domains: hint
            .allowed_domains
            .clone()
            .map(|v| v.into_iter().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect()),
        max_worker_permission_mode: max_worker_perm,
        flat_tools: hint.flat_tools,
    };

    if let Some(raw_cwd) = hint.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let checked = check_external_path(&caller, Path::new(raw_cwd))?;
        caller.default_cwd = Some(checked);
    }

    if let Some(sid) = hint.anchor_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let info = hub
            .info(sid)
            .map_err(|_| format!("Anchor session not found: {sid}"))?;
        if !info.tool.has_process()
            || info.tool == ToolKind::Shell
            || info.bot.is_some()
            || info.parent_id.is_some()
            || info.side_chat
            || info.review.is_some()
            || info.collab.is_some()
        {
            return Err(format!(
                "Session `{sid}` cannot be bound as an external MCP anchor (only top-level AI chat sessions are supported)"
            ));
        }
        if !external_can_access_session(hub, &caller, &info) {
            return Err(format!(
                "External principal `{}` is not authorized to bind anchor session `{sid}`",
                caller.identity.principal_id
            ));
        }
        caller.anchor_session_id = Some(info.id.clone());
        if caller.default_cwd.is_none() {
            let cwd_path = Path::new(&info.cwd);
            caller.default_cwd = Some(if check_external_path(&caller, cwd_path).is_ok() {
                cwd_path.to_path_buf()
            } else {
                PathBuf::from(session_boundary_path(&info))
            });
        }
    }

    Ok(caller)
}

/// Re-validate a pending external confirmation against LIVE host settings at approval time.
/// Preserves the confirm's original effective tier intersected with the live host ceiling so
/// a `Developer` action keeps its original tier unless the host downgraded or revoked the principal.
#[allow(clippy::too_many_arguments)]
pub fn revalidate_external_confirm(
    hub: &Hub,
    settings: &DaemonSettings,
    principal_id: &str,
    domain: &str,
    action: &ActionDef,
    original_tier: Option<ExternalMcpTier>,
    cwd: Option<&str>,
    anchor_session_id: &str,
    client_name: Option<&str>,
) -> Result<ExternalCaller, String> {
    let slug = principal_id
        .strip_prefix("ext:")
        .ok_or_else(|| format!("Invalid external principal ID: {principal_id}"))?;
    let required = match action.external {
        ExternalPolicy::InternalOnly => {
            return Err(format!("Action `{domain}.{}` is not available externally", action.name));
        }
        ExternalPolicy::Allow(min) | ExternalPolicy::RequireAnchor(min) => min,
    };
    let hint = ExternalConnectHint {
        principal_slug: Some(slug.to_string()),
        client_name: client_name.map(str::to_string),
        connection_id: "confirm-resolve".to_string(),
        requested_tier: original_tier.or(Some(required)),
        cwd: cwd.map(str::to_string),
        anchor_session_id: (!anchor_session_id.is_empty()).then(|| anchor_session_id.to_string()),
        allowed_domains: None,
        flat_tools: false,
    };
    let ext = resolve_external_caller(hub, settings, &hint)?;
    let caller = CallerContext::External(Box::new(ext.clone()));
    action_allowed(hub, &caller, settings, domain, action)?;
    Ok(ext)
}

/// Unified authorization check shared by `yi_guide` discovery, `yi_call` dispatch, and flat tools.
pub fn action_allowed(
    hub: &Hub,
    caller: &CallerContext,
    settings: &DaemonSettings,
    domain: &str,
    action: &ActionDef,
) -> Result<(), String> {
    match caller {
        CallerContext::Session { session, role, .. } => {
            session_action_allowed(session, *role, settings, domain, action)
        }
        CallerContext::External(ext) => external_action_allowed(hub, ext, settings, domain, action),
    }
}

/// Static role/tier eligibility used for launch-time MCP `initialize` / `tools/list` surfaces and
/// session-level platform instructions. Deliberately ignores transient `permission_mode == "plan"`
/// on in-session callers so hot-switching from `plan` to an executable mode never leaves a session
/// permanently missing promoted tools or L1 guidance; live `plan`-mode writes remain strictly
/// enforced by `action_allowed` at call time.
pub fn action_role_eligible(
    hub: &Hub,
    caller: &CallerContext,
    settings: &DaemonSettings,
    domain: &str,
    action: &ActionDef,
) -> bool {
    match caller {
        CallerContext::Session { session, role, .. } => {
            if !action.roles.contains(*role) {
                return false;
            }
            if domain == "schedule" && crate::scheduler::ensure_eligible_session(session).is_err() {
                return false;
            }
            if domain == "memory" {
                if !settings.memory.enabled {
                    return false;
                }
                if action.access != ActionAccess::ReadOnly
                    && settings.memory.normalized_policy() == "readonly"
                {
                    return false;
                }
            }
            if domain == "session"
                && action.name == "rename"
                && !crate::gitops::effective_allow_ai_session_rename(settings)
            {
                return false;
            }
            if domain == "worktree"
                && action.name == "rename"
                && !crate::gitops::effective_allow_ai_worktree_rename(settings)
            {
                return false;
            }
            true
        }
        CallerContext::External(ext) => external_action_allowed(hub, ext, settings, domain, action).is_ok(),
    }
}

fn session_action_allowed(
    caller: &SessionInfo,
    role: ActionRoles,
    settings: &DaemonSettings,
    domain: &str,
    action: &ActionDef,
) -> Result<(), String> {
    let is_plan = caller.permission_mode.as_deref() == Some("plan");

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
                "memory" => "Code review side chats only have read-only access to long-term memories".into(),
                "session" => "Code review side chats only support session.info / session.list_related / session.read".into(),
                "review" => "Review side chats only support review.scope / review.diff / review.submit_findings".into(),
                "worktree" => "Code review side chats cannot operate on worktrees".into(),
                "schedule" => "Code review side chats cannot manage scheduled tasks".into(),
                _ => format!("Code review side chats do not support action: {domain}.{}", action.name),
            },
            ActionRoles::WORKER => match domain {
                "memory" => "Collaboration Workers only have read-only access to host personal memories".into(),
                "collab" => "Collaboration Workers can only call `collab.report` and `collab.ask` (cannot spawn nested Workers)".into(),
                "session" => "Collaboration Workers only support `session.info`, `session.list_related`, and `session.read` (within their granted `readScope`)".into(),
                "review" => "Collaboration Workers cannot start or manage code reviews".into(),
                "worktree" => "Collaboration Workers cannot create, modify, or remove worktrees".into(),
                "schedule" => "Collaboration Workers cannot manage scheduled tasks".into(),
                _ => format!("Collaboration Workers do not support action: {domain}.{}", action.name),
            },
            ActionRoles::SIDE => match domain {
                "session" => "Side chats cannot create nested sessions or hand off sessions".into(),
                "review" => "Regular side chats cannot start or manage code reviews".into(),
                "worktree" => "Side chats cannot modify or create worktrees".into(),
                "schedule" => "Scheduled tasks are only supported on top-level structured AI sessions (not side chats)".into(),
                _ => format!("Side chats do not support action: {domain}.{}", action.name),
            },
            _ => {
                if domain == "review" && action.roles.contains(ActionRoles::REVIEW) {
                    "review.scope / review.diff / review.submit_findings are only available inside code review side chats".into()
                } else if domain == "collab" && action.roles.contains(ActionRoles::WORKER) {
                    "`collab.report` and `collab.ask` are only available inside collaboration Worker sessions".into()
                } else {
                    format!("Current session does not support action: {domain}.{}", action.name)
                }
            }
        });
    }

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

    if domain == "session"
        && action.name == "rename"
        && !crate::gitops::effective_allow_ai_session_rename(settings)
    {
        return Err("AI session title renaming via MCP is disabled in host settings".into());
    }

    if domain == "worktree" && action.name == "rename" {
        check_worktree_rename_allowed(caller, settings)?;
    }

    if domain == "schedule" {
        crate::scheduler::ensure_eligible_session(caller).map_err(|e| e.to_string())?;
    }

    if is_plan {
        match action.access {
            ActionAccess::ReadOnly | ActionAccess::CollabSignal | ActionAccess::SelfMetaWrite => {}
            ActionAccess::ScopedWrite | ActionAccess::Confirm => {
                return Err(format!(
                    "Action `{domain}.{}` is not permitted in read-only plan mode",
                    action.name
                ));
            }
        }
    }

    Ok(())
}

fn external_action_allowed(
    hub: &Hub,
    ext: &ExternalCaller,
    settings: &DaemonSettings,
    domain: &str,
    action: &ActionDef,
) -> Result<(), String> {
    if !settings.console_mcp.external.enabled {
        return Err("External MCP server is disabled in host settings".into());
    }
    if let Some(allowed) = &ext.allowed_domains {
        if !allowed.iter().any(|d| d == domain) {
            return Err(format!("Domain `{domain}` is not enabled for this MCP connection"));
        }
    }

    let (min_tier, needs_anchor) = match action.external {
        ExternalPolicy::InternalOnly => {
            return Err(format!(
                "Action `{domain}.{}` is only available inside an AI session",
                action.name
            ));
        }
        ExternalPolicy::Allow(min) => (min, false),
        ExternalPolicy::RequireAnchor(min) => (min, true),
    };

    if ext.tier < min_tier {
        return Err(format!(
            "Action `{domain}.{}` requires external tier `{}` (current tier: `{}`)",
            action.name,
            min_tier.as_str(),
            ext.tier.as_str()
        ));
    }

    if needs_anchor {
        let Some(anchor_sid) = ext.anchor_session_id.as_deref() else {
            return Err(format!(
                "Action `{domain}.{}` requires a bound `--session <id>` anchor for external MCP clients",
                action.name
            ));
        };
        let anchor = hub
            .info(anchor_sid)
            .map_err(|_| format!("Anchor session not found: {anchor_sid}"))?;
        let anchor_role = session_role(&anchor);
        if !action.roles.contains(anchor_role) {
            return Err(format!(
                "Action `{domain}.{}` is not permitted on bound anchor session `{anchor_sid}`",
                action.name
            ));
        }
        if action.access != ActionAccess::ReadOnly {
            check_external_session_access(hub, ext, &anchor, true)?;
        }
    }

    if domain == "memory" {
        if !settings.memory.enabled {
            return Err("Personal long-term memory is disabled on this host".into());
        }
        if action.access != ActionAccess::ReadOnly && settings.memory.normalized_policy() == "readonly" {
            return Err("Personal long-term memory is set to read-only on this host".into());
        }
    }

    if domain == "session"
        && action.name == "rename"
        && !crate::gitops::effective_allow_ai_session_rename(settings)
    {
        return Err("AI session title renaming via MCP is disabled in host settings".into());
    }

    if domain == "worktree" && action.name == "rename" {
        let Some(anchor_sid) = ext.anchor_session_id.as_deref() else {
            return Err("Action `worktree.rename` requires a bound `--session <id>` anchor for external MCP clients".into());
        };
        let anchor = hub
            .info(anchor_sid)
            .map_err(|_| format!("Anchor session not found: {anchor_sid}"))?;
        check_worktree_rename_allowed(&anchor, settings)?;
    }

    if domain == "schedule" {
        let Some(anchor_sid) = ext.anchor_session_id.as_deref() else {
            return Err(format!(
                "Action `{domain}.{}` requires a bound `--session <id>` anchor for external MCP clients",
                action.name
            ));
        };
        let anchor = hub
            .info(anchor_sid)
            .map_err(|_| format!("Anchor session not found: {anchor_sid}"))?;
        crate::scheduler::ensure_eligible_session(&anchor).map_err(|e| e.to_string())?;
    }

    Ok(())
}

fn check_worktree_rename_allowed(target: &SessionInfo, settings: &DaemonSettings) -> Result<(), String> {
    if !crate::gitops::effective_allow_ai_worktree_rename(settings) {
        return Err("AI worktree branch renaming via MCP is disabled in host settings".into());
    }
    match target.worktree.as_ref() {
        None => Err(
            "Session is not in a managed Git worktree; branch renaming is only available inside an isolated managed worktree".into(),
        ),
        Some(wt) if wt.attached => Err(
            "Session is attached to an existing external worktree; its branch cannot be renamed via MCP".into(),
        ),
        Some(_) => Ok(()),
    }
}

/// Expand `~`, resolve symlinks (falling back to the nearest existing ancestor when trailing
/// components do not yet exist), and lexically normalize `.` / `..`.
pub fn canonicalize_best_effort(p: &Path) -> PathBuf {
    let expanded = p
        .to_str()
        .filter(|s| !s.is_empty())
        .map(crate::paths::expand)
        .unwrap_or_else(|| p.to_path_buf());
    if let Ok(c) = std::fs::canonicalize(&expanded) {
        return PathBuf::from(crate::fsapi::strip_verbatim(&c.to_string_lossy()));
    }
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|d| d.join(&expanded))
            .unwrap_or(expanded)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    // Canonicalize the nearest existing ancestor so parent symlinks (e.g. macOS /tmp -> /private/tmp)
    // still align with canonicalized `allowedRoots` when trailing path segments do not yet exist.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = normalized.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            canon = PathBuf::from(crate::fsapi::strip_verbatim(&canon.to_string_lossy()));
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
        cur = parent;
    }
    normalized
}

#[cfg(any(target_os = "macos", test))]
fn posix_path_within_case_insensitive(child: &Path, root: &Path) -> bool {
    let c = child.to_string_lossy().to_ascii_lowercase();
    let r = root.to_string_lossy().to_ascii_lowercase();
    let r_trim = r.trim_end_matches('/');
    if r_trim.is_empty() {
        return r.starts_with('/') && c.starts_with('/');
    }
    c == r_trim || c.starts_with(&format!("{r_trim}/"))
}

#[cfg(target_os = "macos")]
fn is_macos_volume_case_insensitive(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    for anc in path.ancestors() {
        if anc.as_os_str().is_empty() || !anc.exists() {
            continue;
        }
        let Ok(cstr) = CString::new(anc.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `cstr` is a valid NUL-terminated path passed to POSIX `pathconf`.
        // On macOS `_PC_CASE_SENSITIVE` returns `0` for case-insensitive volumes, `1` for case-sensitive, `-1` on error.
        let res = unsafe { libc::pathconf(cstr.as_ptr(), libc::_PC_CASE_SENSITIVE) };
        return res == 0;
    }
    false
}

pub(crate) fn path_within(child: &Path, root: &Path) -> bool {
    if child.starts_with(root) {
        return true;
    }
    #[cfg(windows)]
    {
        let c = child.to_string_lossy().to_ascii_lowercase();
        let r = root.to_string_lossy().to_ascii_lowercase();
        let r_trim = r.trim_end_matches(['\\', '/']);
        c == r_trim || c.starts_with(&format!("{r_trim}\\")) || c.starts_with(&format!("{r_trim}/"))
    }
    #[cfg(target_os = "macos")]
    {
        if !is_macos_volume_case_insensitive(root) {
            return false;
        }
        posix_path_within_case_insensitive(child, root)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

/// Verify a path is permitted for an external MCP caller.
/// When `allowed_roots` is non-empty, `target` must reside inside one of the configured roots.
pub fn check_external_path(ext: &ExternalCaller, target: &Path) -> Result<PathBuf, String> {
    if target.as_os_str().is_empty() {
        return Err("Target path must not be empty".into());
    }
    let resolved = canonicalize_best_effort(target);
    if !ext.allowed_roots.is_empty() && !ext.allowed_roots.iter().any(|r| path_within(&resolved, r)) {
        return Err(format!(
            "Path `{}` is outside the authorized workspace roots for external principal `{}`",
            resolved.display(),
            ext.identity.principal_id
        ));
    }
    Ok(resolved)
}

/// Effective workspace boundary path for a session: managed worktrees live under
/// `~/.yi-console/worktrees/...` while belonging to `worktree.repo_root`.
fn session_boundary_path(target: &SessionInfo) -> &str {
    target
        .worktree
        .as_ref()
        .map(|w| w.repo_root.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.cwd)
}

/// Check whether an external MCP caller may read or mutate `target` session.
///
/// Rules:
/// - Bot sessions are isolated and require `Operator` tier.
/// - Workspace boundary (`allowedRoots`) always applies (evaluated against `worktree.repo_root` or `cwd`).
/// - Sessions created by another external principal (`ext:<other>`, inherited across parent/child)
///   are isolated unless tier is `Operator`.
/// - Sessions owned by this principal (`ext:<self>`) are readable and writable once boundary checks pass.
/// - Ordinary unowned host sessions (including a bound `--session` anchor and its children) are
///   readable if within `allowedRoots`; mutating them requires at least `Developer` tier.
pub fn check_external_session_access(
    hub: &Hub,
    ext: &ExternalCaller,
    target: &SessionInfo,
    write: bool,
) -> Result<(), String> {
    if target.bot.is_some() && ext.tier < ExternalMcpTier::Operator {
        return Err(format!(
            "Bot session `{}` is isolated; external access requires `operator` tier",
            target.id
        ));
    }

    let boundary = session_boundary_path(target);
    if let Err(err) = check_external_path(ext, Path::new(boundary)) {
        if boundary == target.cwd.as_str() || check_external_path(ext, Path::new(&target.cwd)).is_err() {
            return Err(err);
        }
    }

    // Inherit external principal ownership from parent session for side chats / reviews.
    let owner = hub
        .store
        .resource_owner("session", &target.id)
        .ok()
        .flatten()
        .or_else(|| {
            target
                .parent_id
                .as_deref()
                .and_then(|pid| hub.store.resource_owner("session", pid).ok().flatten())
        });

    if let Some(ref owner_pid) = owner {
        if owner_pid == &ext.identity.principal_id {
            return Ok(());
        }
        if owner_pid.starts_with("ext:") && ext.tier < ExternalMcpTier::Operator {
            return Err(format!(
                "Session `{}` belongs to another external principal (`{owner_pid}`); cross-principal access requires `operator` tier",
                target.id
            ));
        }
    }

    if write && owner.is_none() && ext.tier < ExternalMcpTier::Developer {
        return Err(format!(
            "Mutating host session `{}` not created by `{}` requires `developer` tier (current tier: `{}`)",
            target.id,
            ext.identity.principal_id,
            ext.tier.as_str()
        ));
    }
    Ok(())
}

pub fn external_can_access_session(hub: &Hub, ext: &ExternalCaller, target: &SessionInfo) -> bool {
    check_external_session_access(hub, ext, target, false).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_case_insensitive_path_within_never_treats_backslash_as_separator() {
        let root = Path::new("/Users/me/repo");
        assert!(posix_path_within_case_insensitive(Path::new("/Users/me/repo"), root));
        assert!(posix_path_within_case_insensitive(Path::new("/Users/me/REPO/src/lib.rs"), root));
        assert!(!posix_path_within_case_insensitive(Path::new("/Users/me/repo-other/secret"), root));
        // Backslash is a legal filename character on macOS/POSIX, NEVER a path separator.
        assert!(!posix_path_within_case_insensitive(Path::new(r"/Users/me/repo\evil/secret"), root));
        // Root `/` matches absolute POSIX paths only.
        assert!(posix_path_within_case_insensitive(Path::new("/Users/me"), Path::new("/")));
        assert!(!posix_path_within_case_insensitive(Path::new("relative/path"), Path::new("/")));
    }
}
