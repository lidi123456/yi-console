//! Core data model for multi-agent collaboration orchestration (`Run -> Task -> Attempt`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use yi_proto::CollabReadScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollabRunStatus {
    Active,
    Completed,
    Failed,
    Cancelled,
    Archived,
}

impl CollabRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Archived => "archived",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "archived" => Self::Archived,
            _ => Self::Active,
        }
    }
}

/// Authoritative daemon-managed status for a Task / Attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollabTaskStatus {
    Pending,
    Running,
    WaitingApproval,
    WaitingReply,
    Blocked,
    /// Worker submitted `collab.report(done)` and is draining its final turn / background tasks.
    Finishing,
    Completed,
    Failed,
    Cancelled,
}

impl CollabTaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn needs_attention(self) -> bool {
        matches!(self, Self::WaitingApproval | Self::WaitingReply | Self::Blocked)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::WaitingReply => "waiting_reply",
            Self::Blocked => "blocked",
            Self::Finishing => "finishing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "waiting_approval" => Self::WaitingApproval,
            "waiting_reply" => Self::WaitingReply,
            "blocked" => Self::Blocked,
            "finishing" => Self::Finishing,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Pending,
        }
    }
}

/// Distinguishes verified task completion (`Success`) from an unreported natural turn end (`Unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollabOutcome {
    Pending,
    Success,
    Unknown,
    Failed,
    Cancelled,
}

impl CollabOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "success" => Self::Success,
            "unknown" => Self::Unknown,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollabWorkspaceMode {
    #[default]
    Shared,
    Worktree,
}

impl CollabWorkspaceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shared" => Some(Self::Shared),
            "worktree" => Some(Self::Worktree),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollabWorkspaceSource {
    #[default]
    Head,
    WorkingTree,
}

impl CollabWorkspaceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::WorkingTree => "working_tree",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "head" => Some(Self::Head),
            "working_tree" | "working-tree" => Some(Self::WorkingTree),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabRun {
    pub id: String,
    pub principal_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_session_id: Option<String>,
    pub title: String,
    pub base_cwd: String,
    pub status: CollabRunStatus,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabTask {
    pub id: String,
    pub run_id: String,
    pub title: String,
    pub prompt: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    pub read_only: bool,
    pub read_scope: CollabReadScope,
    pub workspace_mode: CollabWorkspaceMode,
    pub workspace_source: CollabWorkspaceSource,
    pub base_cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_commit: Option<String>,
    #[serde(default)]
    pub notify_parent: bool,
    pub status: CollabTaskStatus,
    pub outcome: CollabOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabAttempt {
    pub id: String,
    pub task_id: String,
    pub run_id: String,
    pub attempt_no: u32,
    pub session_id: String,
    pub status: CollabTaskStatus,
    pub outcome: CollabOutcome,
    pub report_done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabQuestion {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// `"pending"` | `"answered"` | `"cancelled"`
    pub status: String,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabEvent {
    pub seq: u64,
    pub ts: i64,
    pub run_id: String,
    pub task_id: String,
    pub attempt_id: String,
    /// `"spawned"` | `"status"` | `"report"` | `"question"` | `"replied"` | `"retried"`
    pub kind: String,
    pub status: CollabTaskStatus,
    pub outcome: CollabOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}
