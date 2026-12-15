//! Unified caller identity and authorization helpers shared across in-session `yi_console`
//! and standalone external MCP (`yi-agentd mcp`).

use super::policy;
use crate::hub::Hub;
use crate::mcp_domain::ActionRoles;
use std::path::{Path, PathBuf};
use yi_proto::{ExternalMcpTier, SessionInfo};

/// Stable caller identity carried across capability dispatch and audit records.
#[derive(Debug, Clone)]
pub struct PrincipalIdentity {
    /// Persistent host-scoped owner key (`session:<sid>` or `ext:<slug>`).
    pub principal_id: String,
    /// Ephemeral transport connection ID used for cancellation cleanup.
    pub connection_id: String,
    /// Human-readable client label for UI display and audit trails.
    pub client_name: Option<String>,
}

/// Request hints supplied by a standalone local external MCP client (`yi-agentd mcp`).
/// Always clamped against host `ExternalMcpSettings`.
#[derive(Debug, Clone, Default)]
pub struct ExternalConnectHint {
    pub principal_slug: Option<String>,
    pub client_name: Option<String>,
    pub connection_id: String,
    pub requested_tier: Option<ExternalMcpTier>,
    pub cwd: Option<String>,
    pub anchor_session_id: Option<String>,
    pub allowed_domains: Option<Vec<String>>,
    pub flat_tools: bool,
}

/// Host-resolved, authoritative external caller context.
#[derive(Debug, Clone)]
pub struct ExternalCaller {
    pub identity: PrincipalIdentity,
    pub registered: bool,
    pub tier: ExternalMcpTier,
    pub allowed_roots: Vec<PathBuf>,
    pub default_cwd: Option<PathBuf>,
    pub anchor_session_id: Option<String>,
    pub allowed_domains: Option<Vec<String>>,
    pub max_worker_permission_mode: Option<String>,
    pub flat_tools: bool,
}

/// Unified caller identity across both in-session `yi_console` and standalone external MCP.
#[derive(Debug, Clone)]
pub enum CallerContext {
    Session {
        session: Box<SessionInfo>,
        role: ActionRoles,
        readonly_memory: bool,
        identity: PrincipalIdentity,
        cwd: PathBuf,
    },
    External(Box<ExternalCaller>),
}

impl CallerContext {
    pub fn from_session(
        session: SessionInfo,
        cwd: PathBuf,
        readonly_memory: bool,
        connection_id: String,
    ) -> Self {
        let role = policy::session_role(&session);
        let principal_id = format!("session:{}", session.id);
        Self::Session {
            session: Box::new(session),
            role,
            readonly_memory,
            identity: PrincipalIdentity {
                principal_id,
                connection_id,
                client_name: None,
            },
            cwd,
        }
    }

    pub fn identity(&self) -> &PrincipalIdentity {
        match self {
            Self::Session { identity, .. } => identity,
            Self::External(ext) => &ext.identity,
        }
    }

    pub fn principal_id(&self) -> &str {
        &self.identity().principal_id
    }

    pub fn connection_id(&self) -> &str {
        &self.identity().connection_id
    }

    pub fn client_name(&self) -> Option<&str> {
        self.identity().client_name.as_deref()
    }

    pub fn is_external(&self) -> bool {
        matches!(self, Self::External(_))
    }

    pub fn session(&self) -> Option<&SessionInfo> {
        match self {
            Self::Session { session, .. } => Some(session),
            Self::External(_) => None,
        }
    }

    pub fn external(&self) -> Option<&ExternalCaller> {
        match self {
            Self::External(ext) => Some(ext),
            Self::Session { .. } => None,
        }
    }

    /// Session ID anchoring session-scoped operations (always `Some` for in-session callers;
    /// optional `--session` for external callers).
    pub fn anchor_session_id(&self) -> Option<&str> {
        match self {
            Self::Session { session, .. } => Some(session.id.as_str()),
            Self::External(ext) => ext.anchor_session_id.as_deref(),
        }
    }

    /// Resolve the bound session (always `Some` for in-session callers; `Some` for external callers with `--session`).
    pub fn bound_session(&self, hub: &Hub) -> Option<SessionInfo> {
        match self {
            Self::Session { session, .. } => Some((**session).clone()),
            Self::External(ext) => ext
                .anchor_session_id
                .as_deref()
                .and_then(|sid| hub.info(sid).ok()),
        }
    }

    /// Session ID to emit desktop/audit events on (if bound to a session).
    pub fn session_id_for_events(&self) -> Option<&str> {
        self.anchor_session_id()
    }

    pub fn default_cwd(&self) -> Option<&Path> {
        match self {
            Self::Session { cwd, .. } => Some(cwd.as_path()),
            Self::External(ext) => ext.default_cwd.as_deref(),
        }
    }

    pub fn effective_cwd(&self, hub: &Hub) -> PathBuf {
        self.default_cwd()
            .map(Path::to_path_buf)
            .or_else(|| self.bound_session(hub).map(|s| PathBuf::from(s.cwd)))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn readonly_memory(&self) -> bool {
        match self {
            Self::Session { readonly_memory, .. } => *readonly_memory,
            Self::External(ext) => ext.tier < ExternalMcpTier::Developer,
        }
    }

    pub fn max_delegated_permission_mode(&self) -> &str {
        match self {
            Self::Session { session, .. } => session.permission_mode.as_deref().unwrap_or("default"),
            Self::External(ext) => ext
                .max_worker_permission_mode
                .as_deref()
                .unwrap_or(match ext.tier {
                    ExternalMcpTier::Readonly => "plan",
                    ExternalMcpTier::Collaborator => "default",
                    ExternalMcpTier::Developer => "acceptEdits",
                    ExternalMcpTier::Operator => "auto",
                }),
        }
    }

    /// Validate that `target` is permitted for this caller (no-op for in-session callers;
    /// enforces host/principal `allowedRoots` for external callers).
    pub fn check_path(&self, target: &Path) -> Result<PathBuf, String> {
        match self {
            Self::Session { .. } => Ok(target.to_path_buf()),
            Self::External(ext) => policy::check_external_path(ext, target),
        }
    }

    /// Resolve an optional path against `effective_cwd(hub)` (defaulting to `effective_cwd` when
    /// omitted/blank, and never resolving relative paths against the daemon's own process cwd),
    /// then validate via `check_path`.
    pub fn resolve_and_check_path(&self, hub: &Hub, raw: Option<&str>) -> Result<PathBuf, String> {
        let candidate = match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => self.effective_cwd(hub),
            Some(s) if Path::new(s).is_absolute() || s.starts_with('~') => PathBuf::from(s),
            Some(rel) => self.effective_cwd(hub).join(rel),
        };
        self.check_path(&candidate)
    }

    /// Check whether this caller is authorized to inspect `target` session.
    pub fn can_access_session(&self, hub: &Hub, target: &SessionInfo) -> bool {
        match self {
            Self::Session { session, .. } => crate::session_mcp::can_read(hub, session, target),
            Self::External(ext) => policy::external_can_access_session(hub, ext, target),
        }
    }

    /// Validate read or write access to `target` session, returning a user-facing denial reason on failure.
    pub fn check_session_access(&self, hub: &Hub, target: &SessionInfo, write: bool) -> Result<(), String> {
        match self {
            Self::Session { session, .. } => {
                // In-session cross-session write actions (e.g. session.send / interrupt / archive)
                // are gated by L2 user confirmation and domain-specific checks rather than family-read grants.
                if write || crate::session_mcp::can_read(hub, session, target) {
                    Ok(())
                } else {
                    Err(format!(
                        "Access denied: session `{}` is not in your conversation family and has no read grant",
                        target.id
                    ))
                }
            }
            Self::External(ext) => policy::check_external_session_access(hub, ext, target, write),
        }
    }
}
