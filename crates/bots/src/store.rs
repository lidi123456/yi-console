//! Daemon-local SQLite persistence (`<base_dir>/bots.db`) for Bots, tasks, rules/events,
//! unified interactions, external YCP connectors/bindings, built-in instances, and transactional outbox.

use crate::config::{BotConfig, PromptSections, Sop, SopHistory};
use crate::ycp::protocol::{Attachment, InteractionOption, OutboxPayload, OutboxTarget};
use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use yi_proto::{error_codes, AppError};

pub use crate::async_store::{AsyncBotStore, DEFAULT_ASYNC_STORE_CONCURRENCY};

pub const MS_PER_DAY: i64 = 86_400_000;
pub const DEFAULT_EVENT_RETENTION_DAYS: u32 = 30;
pub const DEFAULT_RUN_RETENTION_DAYS: u32 = 90;
pub const DEFAULT_INTERACTION_RETENTION_DAYS: u32 = 90;
pub const DEFAULT_PRUNE_BATCH_LIMIT: usize = 500;

pub const MEMORY_MAX_TOTAL: usize = 80;
pub const MEMORY_MAX_SCOPE: usize = 40;
pub const MEMORY_MAX_CHARS: usize = 300;
const RUNS_KEPT: usize = 20;

pub fn hash_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    format!("{:x}", h.finalize())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventDisposition {
    Filtered,
    Recorded,
    Held,
    Observed,
    #[default]
    Queued,
    Delivered,
    Attached,
    Ignored,
    Spawned,
}

impl EventDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Filtered => "filtered",
            Self::Recorded => "recorded",
            Self::Held => "held",
            Self::Observed => "observed",
            Self::Queued => "queued",
            Self::Delivered => "delivered",
            Self::Attached => "attached",
            Self::Ignored => "ignored",
            Self::Spawned => "spawned",
        }
    }
}

impl fmt::Display for EventDisposition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EventDisposition {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "filtered" => Ok(Self::Filtered),
            "recorded" => Ok(Self::Recorded),
            "held" => Ok(Self::Held),
            "observed" => Ok(Self::Observed),
            "queued" => Ok(Self::Queued),
            "delivered" => Ok(Self::Delivered),
            "attached" => Ok(Self::Attached),
            "ignored" => Ok(Self::Ignored),
            "spawned" => Ok(Self::Spawned),
            _ => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.invalidEventDisposition",
                format!("Invalid event disposition: {s}"),
            )
            .param("state", s)
            .into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskState {
    #[default]
    Queued,
    Working,
    NeedsYou,
    Reviewing,
    Ready,
    Failed,
    Done,
    Stopped,
}

impl TaskState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Working => "working",
            Self::NeedsYou => "needsYou",
            Self::Reviewing => "reviewing",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Done => "done",
            Self::Stopped => "stopped",
        }
    }
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Working | Self::NeedsYou | Self::Reviewing)
    }
    pub const fn is_in_flight(self) -> bool {
        matches!(self, Self::Working | Self::NeedsYou | Self::Reviewing)
    }
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }
    pub const fn can_reopen(self) -> bool {
        matches!(self, Self::Ready | Self::NeedsYou | Self::Reviewing)
    }
    pub const fn can_bot_close(self) -> bool {
        matches!(self, Self::Working | Self::NeedsYou | Self::Reviewing | Self::Ready)
    }
    pub const fn accepts_messages(self) -> bool {
        matches!(self, Self::Queued | Self::Working | Self::NeedsYou | Self::Reviewing | Self::Ready)
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskState {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "queued" => Ok(Self::Queued),
            "working" => Ok(Self::Working),
            "needsYou" => Ok(Self::NeedsYou),
            "reviewing" => Ok(Self::Reviewing),
            "ready" => Ok(Self::Ready),
            "failed" => Ok(Self::Failed),
            "done" => Ok(Self::Done),
            "stopped" => Ok(Self::Stopped),
            _ => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.invalidTaskState",
                format!("Invalid task state: {s}"),
            )
            .param("state", s)
            .into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InteractionState {
    #[default]
    Pending,
    Resolved,
    Rejected,
    Expired,
}

impl InteractionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Resolved => "resolved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }
}

impl fmt::Display for InteractionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InteractionState {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "pending" => Ok(Self::Pending),
            "resolved" | "approved" => Ok(Self::Resolved),
            "rejected" => Ok(Self::Rejected),
            "expired" => Ok(Self::Expired),
            _ => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.invalidInteractionState",
                format!("Invalid interaction state: {s}"),
            )
            .param("state", s)
            .into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRef {
    #[serde(default = "default_local")]
    pub host: String,
    pub session_id: String,
}

fn default_local() -> String {
    "local".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotRow {
    pub config: BotConfig,
    pub notes: String,
    pub session: Option<SessionRef>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub struct SavedBotTx {
    pub config: BotConfig,
    pub old: Option<BotRow>,
    pub inbox_row: Option<(i64, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRevision {
    pub revision: u32,
    pub base_revision: u32,
    pub sections: PromptSections,
    #[serde(default)]
    pub sops: Vec<Sop>,
    pub origin: String,
    pub at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptSnapshot {
    #[serde(flatten)]
    sections: PromptSections,
    #[serde(default)]
    sops: Vec<Sop>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestionRow {
    pub id: String,
    pub bot_id: String,
    pub dedupe_key: String,
    pub source: String,
    pub title: String,
    pub why: String,
    pub draft_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// open | started | dismissed
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRow {
    pub id: String,
    pub bot_id: String,
    #[serde(default)]
    pub scope: String,
    pub content: String,
    #[serde(default)]
    pub source: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinInstance {
    pub id: String,
    pub connector_id: String,
    pub name: String,
    pub config: Value,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConnectorRow {
    pub id: String,
    pub name: String,
    /// `standalone` | `managed`
    pub mode: String,
    pub enabled: bool,
    #[serde(skip_serializing)]
    pub token_hash: String,
    /// Safe display prefix (e.g. `ycp_v1_ext_a1b2...`)
    pub token_prefix: String,
    /// Managed mode launch command (e.g. `["python3", "main.py"]`)
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub manifest_dir: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorBindingRow {
    pub id: String,
    pub connector_id: String,
    pub bot_id: String,
    pub enabled: bool,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub meta: Value,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRow {
    pub id: String,
    pub connector_id: String,
    pub bot_id: String,
    pub event_key: String,
    pub event_type: String,
    pub thread: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub channel_type: String,
    #[serde(default)]
    pub channel_name: String,
    #[serde(default)]
    pub reply_to_id: Option<String>,
    #[serde(default)]
    pub is_thread_scoped: bool,
    pub sender: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub sender_role: String,
    pub addressed: bool,
    pub text: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub meta: Value,
    pub at: i64,
    pub disposition: EventDisposition,
    #[serde(default)]
    pub matched_rule_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRow {
    pub id: String,
    pub bot_id: String,
    pub host: String,
    #[serde(default)]
    pub session_id: Option<String>,
    pub state: TaskState,
    pub title: String,
    #[serde(default)]
    pub event_ids: Vec<String>,
    #[serde(default)]
    pub threads: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub worktree: Option<Value>,
    #[serde(default)]
    pub spec: Value,
    #[serde(default)]
    pub last_report: Option<Value>,
    #[serde(default)]
    pub hold: bool,
    #[serde(default)]
    pub manual: bool,
    pub created_at: i64,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleaned_at: Option<i64>,
}

/// Interaction kinds tied exclusively to a task's active lifecycle.
/// Stale pending rows of these kinds on an already-terminal task cannot succeed if clicked
/// and are safely settled/expired before deleting the task record.
pub const TASK_DELETABLE_STALE_INTERACTION_KINDS: &[&str] =
    &["task_ready", "task_decision", "upgrade_worktree"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteTaskRecordResult {
    Deleted,
    NotFound,
    NotTerminal(TaskState),
    HasUncleanedSessions,
    HasKeptWorktree,
    HasPendingInteraction,
}

impl TaskRow {
    pub fn active(&self) -> bool {
        self.state.is_active()
    }
    pub fn mode(&self) -> &str {
        match self.spec["mode"].as_str() {
            Some(m @ ("worktree" | "repo" | "scratch")) => m,
            _ if self.worktree.is_some() => "worktree",
            _ if !self.workspace.is_empty() => "repo",
            _ => "scratch",
        }
    }
    /// True when this task still has uncleaned `priorSessions` entries.
    /// For legacy rows created before per-entry `cleaned` flags existed,
    /// `cleaned_at.is_some() && session_id.is_none()` treats old entries as already cleaned.
    pub fn has_uncleaned_prior_sessions(&self) -> bool {
        if self.cleaned_at.is_some() && self.session_id.is_none() {
            return false;
        }
        self.spec["priorSessions"].as_array().is_some_and(|arr| {
            arr.iter().any(|p| {
                p["sessionId"]
                    .as_str()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                    && p["cleaned"].as_bool() != Some(true)
            })
        })
    }
}

fn default_attention_source() -> String {
    "notify".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attention {
    pub id: String,
    pub bot_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    /// Origin category: `"notify"` (chat-backed `notify_human`), `"system"` (background engine alert), or `"task"`.
    #[serde(default = "default_attention_source")]
    pub source: String,
    pub text: String,
    pub urgency: String,
    pub at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalCardRef {
    pub connector_id: String,
    pub outbox_id: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub external_message_id: Option<String>,
}

/// Unified human-in-the-loop interaction (replaces legacy ApprovalRow + PendingChange + TaskQuestion + confirm).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InteractionRow {
    pub id: String,
    pub bot_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub event_id: Option<String>,
    /// `reply` | `send` | `tool` | `spawn_task` | `task_decision` | `task_ready` | `upgrade_worktree` | `config_change` | `claim_owner` | `confirm`
    pub kind: String,
    pub state: InteractionState,
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub details: Option<String>,
    /// Kind-specific action payload (e.g. reply draft, tool call args, spawn_task args, config patch).
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub options: Vec<InteractionOption>,
    #[serde(default)]
    pub allow_edit: bool,
    #[serde(default)]
    pub allow_always: bool,
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub option_id: Option<String>,
    #[serde(default)]
    pub edited_text: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub resolved_by: Option<String>,
    #[serde(default)]
    pub result: Option<String>,
    /// External notification cards sent for this interaction so resolution updates them cleanly.
    #[serde(default)]
    pub external_refs: Vec<ExternalCardRef>,
    pub created_at: i64,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub resolved_at: Option<i64>,
}

/// Extract all deduplicated event IDs referenced by an interaction (`event_id` plus any
/// `payload.args.event_ids` for multi-event `spawn_task` confirmations).
pub fn collect_interaction_event_ids(event_id: Option<&str>, payload: &Value, out: &mut Vec<String>) {
    if let Some(eid) = event_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !out.iter().any(|x| x == eid) {
            out.push(eid.to_string());
        }
    }
    if let Some(arr) = payload.pointer("/args/event_ids").and_then(Value::as_array) {
        for v in arr {
            if let Some(eid) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !out.iter().any(|x| x == eid) {
                    out.push(eid.to_string());
                }
            }
        }
    }
}

impl InteractionRow {
    pub fn referenced_event_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        collect_interaction_event_ids(self.event_id.as_deref(), &self.payload, &mut out);
        out
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxRow {
    pub id: String,
    pub idempotency_key: String,
    pub connector_id: String,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub binding_id: Option<String>,
    /// `reply` | `send` | `notify` | `confirm` | `update` | `react`
    pub action: String,
    pub target: OutboxTarget,
    pub payload: OutboxPayload,
    /// `pending` | `leased` | `sent` | `gone` | `failed`
    pub state: String,
    #[serde(default)]
    pub lease_token: Option<String>,
    #[serde(default)]
    pub lease_expires_at: Option<i64>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub external_message_id: Option<String>,
    pub next_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRun {
    pub id: String,
    pub bot_id: String,
    pub routine_id: String,
    pub name: String,
    pub state: String,
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub summary: String,
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
}

/// Configurable retention windows and batch cap for [`Store::prune_telemetry`].
///
/// Any `*_retention_days` set to `0` disables pruning for that table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPolicy {
    /// Retention window in days for terminal `ycp_events` rows (default: 30).
    pub event_retention_days: u32,
    /// Retention window in days for terminal `routine_runs` rows (default: 90).
    pub run_retention_days: u32,
    /// Retention window in days for terminal `interactions` rows (default: 90).
    pub interaction_retention_days: u32,
    /// Maximum rows deleted per table in a single sweep (default: 500).
    pub batch_limit: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            event_retention_days: DEFAULT_EVENT_RETENTION_DAYS,
            run_retention_days: DEFAULT_RUN_RETENTION_DAYS,
            interaction_retention_days: DEFAULT_INTERACTION_RETENTION_DAYS,
            batch_limit: DEFAULT_PRUNE_BATCH_LIMIT,
        }
    }
}

/// Summary of rows removed during one [`Store::prune_telemetry`] sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub events_deleted: usize,
    pub runs_deleted: usize,
    pub interactions_deleted: usize,
}

impl PruneReport {
    pub const fn total_deleted(&self) -> usize {
        self.events_deleted + self.runs_deleted + self.interactions_deleted
    }
}

#[derive(Clone)]
pub struct Store {
    db: Arc<Mutex<Connection>>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-16000; PRAGMA foreign_keys=ON;",
        )?;
        Self::init(&c)?;
        Ok(Store {
            db: Arc::new(Mutex::new(c)),
        })
    }

    pub fn open_memory() -> Result<Store> {
        let c = Connection::open_in_memory()?;
        Self::init(&c)?;
        Ok(Store {
            db: Arc::new(Mutex::new(c)),
        })
    }

    fn ensure_column(c: &Connection, table: &str, col: &str, def: &str) -> Result<()> {
        let mut st = c.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = st
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(std::result::Result::ok)
            .any(|name| name == col);
        if !exists {
            c.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"), [])?;
        }
        Ok(())
    }

    fn migrate(c: &Connection) -> Result<()> {
        for (table, col, def) in [
            ("bots", "notes", "TEXT NOT NULL DEFAULT ''"),
            ("bots", "session_host", "TEXT"),
            ("bots", "session_id", "TEXT"),
            ("bots", "created_at", "INTEGER NOT NULL DEFAULT 0"),
            ("bots", "updated_at", "INTEGER NOT NULL DEFAULT 0"),
            ("bot_prompts", "base_revision", "INTEGER NOT NULL DEFAULT 0"),
            ("bot_memories", "scope", "TEXT NOT NULL DEFAULT ''"),
            ("bot_memories", "source", "TEXT NOT NULL DEFAULT 'owner'"),
            ("bot_memories", "updated_at", "INTEGER NOT NULL DEFAULT 0"),
            ("builtin_instances", "enabled", "INTEGER NOT NULL DEFAULT 1"),
            ("external_connectors", "mode", "TEXT NOT NULL DEFAULT 'standalone'"),
            ("external_connectors", "enabled", "INTEGER NOT NULL DEFAULT 1"),
            ("external_connectors", "token_hash", "TEXT NOT NULL DEFAULT ''"),
            ("external_connectors", "token_prefix", "TEXT NOT NULL DEFAULT ''"),
            ("external_connectors", "command_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("external_connectors", "cwd", "TEXT NOT NULL DEFAULT ''"),
            ("external_connectors", "config_json", "TEXT NOT NULL DEFAULT '{}'"),
            ("external_connectors", "manifest_dir", "TEXT NOT NULL DEFAULT ''"),
            ("external_connectors", "created_at", "INTEGER NOT NULL DEFAULT 0"),
            ("external_connectors", "updated_at", "INTEGER NOT NULL DEFAULT 0"),
            ("connector_bindings", "enabled", "INTEGER NOT NULL DEFAULT 1"),
            ("connector_bindings", "scopes_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("connector_bindings", "meta_json", "TEXT NOT NULL DEFAULT '{}'"),
            ("connector_bindings", "created_at", "INTEGER NOT NULL DEFAULT 0"),
            ("ycp_events", "event_type", "TEXT NOT NULL DEFAULT 'im.message.created'"),
            ("ycp_events", "channel_id", "TEXT NOT NULL DEFAULT ''"),
            ("ycp_events", "channel_type", "TEXT NOT NULL DEFAULT 'group'"),
            ("ycp_events", "channel_name", "TEXT NOT NULL DEFAULT ''"),
            ("ycp_events", "reply_to_id", "TEXT"),
            ("ycp_events", "is_thread_scoped", "INTEGER NOT NULL DEFAULT 0"),
            ("ycp_events", "sender_name", "TEXT NOT NULL DEFAULT ''"),
            ("ycp_events", "sender_role", "TEXT NOT NULL DEFAULT 'user'"),
            ("ycp_events", "addressed", "INTEGER NOT NULL DEFAULT 0"),
            ("ycp_events", "url", "TEXT"),
            ("ycp_events", "attachments_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("ycp_events", "meta", "TEXT NOT NULL DEFAULT '{}'"),
            ("ycp_events", "matched_rule_id", "TEXT"),
            ("ycp_events", "task_id", "TEXT"),
            ("ycp_events", "note", "TEXT NOT NULL DEFAULT ''"),
            ("tasks", "host", "TEXT NOT NULL DEFAULT 'local'"),
            ("tasks", "session_id", "TEXT"),
            ("tasks", "event_ids", "TEXT NOT NULL DEFAULT '[]'"),
            ("tasks", "threads", "TEXT NOT NULL DEFAULT '[]'"),
            ("tasks", "cwd", "TEXT NOT NULL DEFAULT ''"),
            ("tasks", "workspace", "TEXT NOT NULL DEFAULT ''"),
            ("tasks", "worktree", "TEXT"),
            ("tasks", "spec", "TEXT NOT NULL DEFAULT '{}'"),
            ("tasks", "last_report", "TEXT"),
            ("tasks", "hold", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "manual", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "started_at", "INTEGER"),
            ("tasks", "ended_at", "INTEGER"),
            ("tasks", "cleaned_at", "INTEGER"),
            ("attention", "task_id", "TEXT"),
            ("attention", "source", "TEXT NOT NULL DEFAULT 'notify'"),
            ("attention", "urgency", "TEXT NOT NULL DEFAULT 'normal'"),
            ("attention", "resolved_at", "INTEGER"),
            ("interactions", "task_id", "TEXT"),
            ("interactions", "event_id", "TEXT"),
            ("interactions", "details", "TEXT"),
            ("interactions", "payload_json", "TEXT NOT NULL DEFAULT '{}'"),
            ("interactions", "options_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("interactions", "allow_edit", "INTEGER NOT NULL DEFAULT 0"),
            ("interactions", "allow_always", "INTEGER NOT NULL DEFAULT 0"),
            ("interactions", "decision", "TEXT"),
            ("interactions", "option_id", "TEXT"),
            ("interactions", "edited_text", "TEXT"),
            ("interactions", "comment", "TEXT"),
            ("interactions", "resolved_by", "TEXT"),
            ("interactions", "result", "TEXT"),
            ("interactions", "external_refs_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("interactions", "expires_at", "INTEGER"),
            ("interactions", "resolved_at", "INTEGER"),
            ("ycp_outbox", "bot_id", "TEXT"),
            ("ycp_outbox", "binding_id", "TEXT"),
            ("ycp_outbox", "target_json", "TEXT NOT NULL DEFAULT '{}'"),
            ("ycp_outbox", "payload_json", "TEXT NOT NULL DEFAULT '{}'"),
            ("ycp_outbox", "lease_token", "TEXT"),
            ("ycp_outbox", "lease_expires_at", "INTEGER"),
            ("ycp_outbox", "attempts", "INTEGER NOT NULL DEFAULT 0"),
            ("ycp_outbox", "error", "TEXT"),
            ("ycp_outbox", "external_message_id", "TEXT"),
            ("ycp_outbox", "next_at", "INTEGER NOT NULL DEFAULT 0"),
            ("ycp_outbox", "updated_at", "INTEGER NOT NULL DEFAULT 0"),
            ("routine_runs", "manual", "INTEGER NOT NULL DEFAULT 0"),
            ("routine_runs", "summary", "TEXT NOT NULL DEFAULT ''"),
            ("routine_runs", "ended_at", "INTEGER"),
        ] {
            Self::ensure_column(c, table, col, def)?;
        }
        Ok(())
    }

    fn init(c: &Connection) -> Result<()> {
        c.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS bots (
                id TEXT PRIMARY KEY,
                config TEXT NOT NULL,
                notes TEXT NOT NULL DEFAULT '',
                session_host TEXT,
                session_id TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS bot_prompts (
                bot_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                base_revision INTEGER NOT NULL DEFAULT 0,
                sections TEXT NOT NULL,
                origin TEXT NOT NULL,
                at INTEGER NOT NULL,
                PRIMARY KEY (bot_id, revision)
            );
            CREATE TABLE IF NOT EXISTS bot_memories (
                id TEXT PRIMARY KEY,
                bot_id TEXT NOT NULL,
                scope TEXT NOT NULL DEFAULT '',
                content TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'owner',
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS bot_suggestions (
                id TEXT PRIMARY KEY,
                bot_id TEXT NOT NULL,
                dedupe_key TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'system',
                title TEXT NOT NULL,
                why TEXT NOT NULL DEFAULT '',
                draft_prompt TEXT NOT NULL DEFAULT '',
                link TEXT,
                status TEXT NOT NULL DEFAULT 'open',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS bot_inbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                bot_id TEXT NOT NULL,
                data TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS builtin_instances (
                id TEXT PRIMARY KEY,
                connector_id TEXT NOT NULL,
                name TEXT NOT NULL,
                config TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1
            );

            CREATE TABLE IF NOT EXISTS external_connectors (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                mode TEXT NOT NULL DEFAULT 'standalone',
                enabled INTEGER NOT NULL DEFAULT 1,
                token_hash TEXT NOT NULL,
                token_prefix TEXT NOT NULL,
                command_json TEXT NOT NULL DEFAULT '[]',
                cwd TEXT NOT NULL DEFAULT '',
                config_json TEXT NOT NULL DEFAULT '{}',
                manifest_dir TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS connector_bindings (
                id TEXT PRIMARY KEY,
                connector_id TEXT NOT NULL,
                bot_id TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                scopes_json TEXT NOT NULL DEFAULT '[]',
                meta_json TEXT NOT NULL DEFAULT '{}',
                created_at INTEGER NOT NULL,
                UNIQUE(connector_id, bot_id)
            );

            CREATE TABLE IF NOT EXISTS ycp_events (
                id TEXT PRIMARY KEY,
                connector_id TEXT NOT NULL,
                bot_id TEXT NOT NULL,
                event_key TEXT NOT NULL,
                event_type TEXT NOT NULL DEFAULT 'im.message.created',
                thread TEXT NOT NULL,
                channel_id TEXT NOT NULL DEFAULT '',
                channel_type TEXT NOT NULL DEFAULT 'group',
                channel_name TEXT NOT NULL DEFAULT '',
                reply_to_id TEXT,
                is_thread_scoped INTEGER NOT NULL DEFAULT 0,
                sender_id TEXT NOT NULL,
                sender_name TEXT NOT NULL DEFAULT '',
                sender_role TEXT NOT NULL DEFAULT 'user',
                addressed INTEGER NOT NULL DEFAULT 0,
                text TEXT NOT NULL,
                url TEXT,
                attachments_json TEXT NOT NULL DEFAULT '[]',
                meta TEXT NOT NULL DEFAULT '{}',
                at INTEGER NOT NULL,
                disposition TEXT NOT NULL,
                matched_rule_id TEXT,
                task_id TEXT,
                note TEXT NOT NULL DEFAULT '',
                UNIQUE(connector_id, bot_id, event_key)
            );

            CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                bot_id TEXT NOT NULL,
                host TEXT NOT NULL DEFAULT 'local',
                session_id TEXT,
                state TEXT NOT NULL,
                title TEXT NOT NULL,
                event_ids TEXT NOT NULL DEFAULT '[]',
                threads TEXT NOT NULL DEFAULT '[]',
                cwd TEXT NOT NULL DEFAULT '',
                workspace TEXT NOT NULL DEFAULT '',
                worktree TEXT,
                spec TEXT NOT NULL DEFAULT '{}',
                last_report TEXT,
                hold INTEGER NOT NULL DEFAULT 0,
                manual INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                started_at INTEGER,
                ended_at INTEGER,
                cleaned_at INTEGER
            );

            CREATE TABLE IF NOT EXISTS attention (
                id TEXT PRIMARY KEY,
                bot_id TEXT NOT NULL,
                task_id TEXT,
                source TEXT NOT NULL DEFAULT 'notify',
                text TEXT NOT NULL,
                urgency TEXT NOT NULL DEFAULT 'normal',
                at INTEGER NOT NULL,
                resolved_at INTEGER
            );

            CREATE TABLE IF NOT EXISTS interactions (
                id TEXT PRIMARY KEY,
                bot_id TEXT NOT NULL,
                task_id TEXT,
                event_id TEXT,
                kind TEXT NOT NULL,
                state TEXT NOT NULL,
                title TEXT NOT NULL,
                summary TEXT NOT NULL,
                details TEXT,
                payload_json TEXT NOT NULL DEFAULT '{}',
                options_json TEXT NOT NULL DEFAULT '[]',
                allow_edit INTEGER NOT NULL DEFAULT 0,
                allow_always INTEGER NOT NULL DEFAULT 0,
                decision TEXT,
                option_id TEXT,
                edited_text TEXT,
                comment TEXT,
                resolved_by TEXT,
                result TEXT,
                external_refs_json TEXT NOT NULL DEFAULT '[]',
                created_at INTEGER NOT NULL,
                expires_at INTEGER,
                resolved_at INTEGER
            );

            CREATE TABLE IF NOT EXISTS ycp_outbox (
                id TEXT PRIMARY KEY,
                idempotency_key TEXT NOT NULL UNIQUE,
                connector_id TEXT NOT NULL,
                bot_id TEXT,
                binding_id TEXT,
                action TEXT NOT NULL,
                target_json TEXT NOT NULL DEFAULT '{}',
                payload_json TEXT NOT NULL DEFAULT '{}',
                state TEXT NOT NULL,
                lease_token TEXT,
                lease_expires_at INTEGER,
                attempts INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                external_message_id TEXT,
                next_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS routine_runs (
                id TEXT PRIMARY KEY,
                bot_id TEXT NOT NULL,
                routine_id TEXT NOT NULL,
                name TEXT NOT NULL,
                state TEXT NOT NULL,
                manual INTEGER NOT NULL DEFAULT 0,
                summary TEXT NOT NULL DEFAULT '',
                started_at INTEGER NOT NULL,
                ended_at INTEGER
            );

            CREATE TABLE IF NOT EXISTS kv (
                ns TEXT NOT NULL,
                k TEXT NOT NULL,
                v TEXT NOT NULL,
                PRIMARY KEY (ns, k)
            );
            ",
        )?;
        Self::migrate(c)?;
        c.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_bot_memories_bot ON bot_memories(bot_id, scope, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_bot_suggestions_bot_status ON bot_suggestions(bot_id, status, expires_at);
            CREATE INDEX IF NOT EXISTS idx_bot_suggestions_dedupe ON bot_suggestions(bot_id, dedupe_key);
            CREATE INDEX IF NOT EXISTS idx_bot_inbox_bot ON bot_inbox(bot_id, id);
            CREATE INDEX IF NOT EXISTS idx_bindings_conn ON connector_bindings(connector_id);
            CREATE INDEX IF NOT EXISTS idx_bindings_bot ON connector_bindings(bot_id);
            CREATE INDEX IF NOT EXISTS idx_ycp_events_bot ON ycp_events(bot_id, at DESC);
            CREATE INDEX IF NOT EXISTS idx_ycp_events_disp_at ON ycp_events(disposition, at);
            CREATE INDEX IF NOT EXISTS idx_ycp_events_thread ON ycp_events(bot_id, thread);
            CREATE INDEX IF NOT EXISTS idx_ycp_events_bot_task ON ycp_events(bot_id, task_id);
            CREATE INDEX IF NOT EXISTS idx_tasks_bot ON tasks(bot_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_tasks_session ON tasks(session_id);
            CREATE INDEX IF NOT EXISTS idx_attention_bot_resolved ON attention(bot_id, resolved_at);
            CREATE INDEX IF NOT EXISTS idx_attention_bot_task ON attention(bot_id, task_id);
            CREATE INDEX IF NOT EXISTS idx_interactions_state ON interactions(state, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_interactions_bot ON interactions(bot_id, state, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_interactions_bot_task ON interactions(bot_id, task_id, state);
            CREATE INDEX IF NOT EXISTS idx_interactions_expires ON interactions(state, expires_at);
            CREATE INDEX IF NOT EXISTS idx_ycp_outbox_due ON ycp_outbox(connector_id, state, next_at);
            CREATE INDEX IF NOT EXISTS idx_ycp_outbox_state_next ON ycp_outbox(state, next_at);
            CREATE INDEX IF NOT EXISTS idx_ycp_outbox_state_lease ON ycp_outbox(state, lease_expires_at);
            CREATE INDEX IF NOT EXISTS idx_ycp_outbox_bot ON ycp_outbox(bot_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_routine_runs_bot ON routine_runs(bot_id, routine_id, started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_routine_runs_state_started ON routine_runs(state, started_at);
            ",
        )?;
        Ok(())
    }

    // ---------- Bots ----------

    fn parse_bot_row_inner(r: &rusqlite::Row, strict: bool) -> rusqlite::Result<BotRow> {
        let row_id: String = r.get(0)?;
        let cfg_raw: String = r.get(1)?;
        let mut config: BotConfig = match serde_json::from_str(&cfg_raw) {
            Ok(c) => c,
            Err(e) if strict => {
                return Err(rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                ));
            }
            Err(e) => {
                eprintln!("[bots store] failed to parse config for bot `{row_id}`: {e}");
                BotConfig {
                    id: row_id.clone(),
                    name: format!("Bot ({row_id})"),
                    avatar: None,
                    enabled: false,
                    dry_run: true,
                    workspaces: vec![],
                    bot: crate::config::SessionSpec {
                        host: "local".into(),
                        cwd: String::new(),
                        tool: "claude".into(),
                        model: None,
                        effort: None,
                        permission_mode: None,
                        account_id: None,
                    },
                    task: Default::default(),
                    triggers: vec![],
                    notify: vec!["app".into()],
                    rules: vec![],
                    policy: Default::default(),
                    owners: vec![],
                    budget: Default::default(),
                    routines: vec![],
                    active_hours: None,
                    prompt: Default::default(),
                    sops: vec![],
                    prompt_revision: 0,
                    compact_at: 70,
                    tidy_up: Default::default(),
                    look_around: Default::default(),
                }
            }
        };
        if config.id.is_empty() {
            config.id = row_id;
        }
        let host: Option<String> = r.get(3)?;
        let sid: Option<String> = r.get(4)?;
        let session = sid.map(|session_id| SessionRef {
            host: host.unwrap_or_else(|| "local".into()),
            session_id,
        });
        Ok(BotRow {
            config,
            notes: r.get(2)?,
            session,
            created_at: r.get(5)?,
            updated_at: r.get(6)?,
        })
    }

    fn parse_bot_row_strict(r: &rusqlite::Row) -> rusqlite::Result<BotRow> {
        Self::parse_bot_row_inner(r, true)
    }

    fn parse_bot_row_lenient(r: &rusqlite::Row) -> rusqlite::Result<BotRow> {
        Self::parse_bot_row_inner(r, false)
    }

    pub fn bots(&self) -> Result<Vec<BotRow>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT id, config, notes, session_host, session_id, created_at, updated_at FROM bots ORDER BY created_at")?;
        let rows = st.query_map([], Self::parse_bot_row_lenient)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn bot(&self, id: &str) -> Result<BotRow> {
        let c = self.db.lock().unwrap();
        c.query_row(
            "SELECT id, config, notes, session_host, session_id, created_at, updated_at FROM bots WHERE id = ?1",
            [id],
            Self::parse_bot_row_strict,
        )
        .optional()?
        .ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "bots.notFound", format!("Bot not found: {id}"))
                .param("id", id)
                .into()
        })
    }

    #[cfg(test)]
    pub(crate) fn overwrite_bot_config_raw(&self, id: &str, cfg: &BotConfig) -> Result<()> {
        let c = self.db.lock().unwrap();
        let json = serde_json::to_string(cfg)?;
        c.execute("UPDATE bots SET config = ?1 WHERE id = ?2", params![json, id])?;
        Ok(())
    }

    pub fn save_bot_tx<F>(
        &self,
        id: &str,
        origin: &str,
        now: i64,
        allowed_agents: Option<&[String]>,
        mutator: F,
    ) -> Result<SavedBotTx>
    where
        F: FnOnce(Option<&BotRow>) -> Result<(BotConfig, Option<String>)>,
    {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old = tx
            .query_row(
                "SELECT id, config, notes, session_host, session_id, created_at, updated_at FROM bots WHERE id = ?1",
                [id],
                Self::parse_bot_row_strict,
            )
            .optional()?;

        let ns = format!("bot:{id}");
        let mut history: SopHistory = tx
            .query_row("SELECT v FROM kv WHERE ns = ?1 AND k = 'sop_history'", [&ns], |r| r.get::<_, String>(0))
            .optional()?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(o) = &old {
            for s in &o.config.sops {
                history.record_sop_id(&s.id, s.version);
            }
        }

        let (mut next, inbox_update) = mutator(old.as_ref())?;
        next.id = id.to_string();
        next.normalize_with_sop_history(&mut history);
        if let Some(o) = &old {
            next.bump_sop_versions_with_history(&o.config.sops, &mut history);
        } else {
            next.bump_sop_versions_with_history(&[], &mut history);
        }
        next.validate_with_allowed_diff(old.as_ref().map(|o| &o.config), allowed_agents)?;

        let base_rev = old.as_ref().map(|o| o.config.prompt_revision).unwrap_or(0);
        let prompt_changed = old
            .as_ref()
            .map_or(true, |o| o.config.prompt != next.prompt || o.config.sops != next.sops);
        if prompt_changed {
            next.prompt_revision = base_rev + 1;
            let snap = PromptSnapshot {
                sections: next.prompt.clone(),
                sops: next.sops.clone(),
            };
            tx.execute(
                "INSERT OR REPLACE INTO bot_prompts (bot_id, revision, base_revision, sections, origin, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, next.prompt_revision, base_rev, serde_json::to_string(&snap)?, origin, now],
            )?;
        } else {
            next.prompt_revision = base_rev;
        }

        let created = old.as_ref().map(|o| o.created_at).unwrap_or(now);
        let notes = old.as_ref().map(|o| o.notes.clone()).unwrap_or_default();
        let sh = old.as_ref().and_then(|o| o.session.as_ref().map(|s| s.host.clone()));
        let sid = old.as_ref().and_then(|o| o.session.as_ref().map(|s| s.session_id.clone()));
        tx.execute(
            "INSERT OR REPLACE INTO bots (id, config, notes, session_host, session_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, serde_json::to_string(&next)?, notes, sh, sid, created, now],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO kv (ns, k, v) VALUES (?1, 'sop_history', ?2)",
            params![ns, serde_json::to_string(&history)?],
        )?;
        let inbox_row = if let Some(raw) = inbox_update {
            tx.execute(
                "INSERT INTO bot_inbox (bot_id, data, created_at) VALUES (?1, ?2, ?3)",
                params![id, raw, now],
            )?;
            Some((tx.last_insert_rowid(), raw))
        } else {
            None
        };
        tx.commit()?;
        Ok(SavedBotTx {
            config: next,
            old,
            inbox_row,
        })
    }

    pub fn set_bot_session(&self, id: &str, session: Option<SessionRef>) -> Result<()> {
        let c = self.db.lock().unwrap();
        let (h, s) = match session {
            Some(r) => (Some(r.host), Some(r.session_id)),
            None => (None, None),
        };
        c.execute("UPDATE bots SET session_host = ?2, session_id = ?3 WHERE id = ?1", params![id, h, s])?;
        Ok(())
    }

    pub fn set_notes(&self, id: &str, notes: &str) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute("UPDATE bots SET notes = ?2 WHERE id = ?1", params![id, notes])?;
        Ok(())
    }

    pub fn delete_bot(&self, id: &str) -> Result<()> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for sql in [
            "DELETE FROM bots WHERE id = ?1",
            "DELETE FROM bot_prompts WHERE bot_id = ?1",
            "DELETE FROM bot_memories WHERE bot_id = ?1",
            "DELETE FROM bot_suggestions WHERE bot_id = ?1",
            "DELETE FROM bot_inbox WHERE bot_id = ?1",
            "DELETE FROM connector_bindings WHERE bot_id = ?1",
            "DELETE FROM ycp_events WHERE bot_id = ?1",
            "DELETE FROM tasks WHERE bot_id = ?1",
            "DELETE FROM attention WHERE bot_id = ?1",
            "DELETE FROM interactions WHERE bot_id = ?1",
            "DELETE FROM ycp_outbox WHERE bot_id = ?1",
            "DELETE FROM routine_runs WHERE bot_id = ?1",
        ] {
            tx.execute(sql, [id])?;
        }
        tx.execute("DELETE FROM kv WHERE ns = ?1", [format!("bot:{id}")])?;
        tx.commit()?;
        Ok(())
    }

    pub fn prompts(&self, bot_id: &str) -> Result<Vec<PromptRevision>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT revision, base_revision, sections, origin, at FROM bot_prompts WHERE bot_id = ?1 ORDER BY revision DESC")?;
        let rows = st
            .query_map([bot_id], |r| {
                let raw: String = r.get(2)?;
                let snap: PromptSnapshot = serde_json::from_str(&raw).unwrap_or_default();
                Ok(PromptRevision {
                    revision: r.get(0)?,
                    base_revision: r.get(1)?,
                    sections: snap.sections,
                    sops: snap.sops,
                    origin: r.get(3)?,
                    at: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---------- Memories ----------

    pub fn memories(&self, bot_id: &str, scope: Option<&str>) -> Result<Vec<MemoryRow>> {
        let c = self.db.lock().unwrap();
        let mut out = vec![];
        if let Some(sc) = scope {
            let mut st = c.prepare("SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories WHERE bot_id = ?1 AND scope = ?2 ORDER BY updated_at DESC")?;
            for r in st.query_map(params![bot_id, sc], Self::parse_memory)? {
                out.push(r?);
            }
        } else {
            let mut st = c.prepare("SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories WHERE bot_id = ?1 ORDER BY updated_at DESC")?;
            for r in st.query_map([bot_id], Self::parse_memory)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn memories_for_task(&self, bot_id: &str, host: &str, workspace: &str) -> Result<Vec<MemoryRow>> {
        let ws = BotConfig::workspace_key(host, workspace);
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories WHERE bot_id = ?1 AND (scope = '' OR scope = ?2) ORDER BY updated_at DESC")?;
        let rows = st.query_map(params![bot_id, ws], Self::parse_memory)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn memory(&self, id: &str) -> Result<MemoryRow> {
        let c = self.db.lock().unwrap();
        c.query_row("SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories WHERE id = ?1", [id], Self::parse_memory)
            .optional()?
            .ok_or_else(|| {
                AppError::coded(error_codes::NOT_FOUND, "bots.memoryNotFound", format!("Memory not found: {id}"))
                    .param("id", id)
                    .into()
            })
    }

    fn parse_memory(r: &rusqlite::Row) -> rusqlite::Result<MemoryRow> {
        Ok(MemoryRow {
            id: r.get(0)?,
            bot_id: r.get(1)?,
            scope: r.get(2)?,
            content: r.get(3)?,
            source: r.get(4)?,
            updated_at: r.get(5)?,
        })
    }

    pub fn save_memory(&self, bot_id: &str, id: Option<&str>, scope: &str, content: &str, source: &str, now: i64) -> Result<MemoryRow> {
        let content = content.trim();
        if content.is_empty() || content.chars().count() > MEMORY_MAX_CHARS {
            bail!("Memory content must be 1..={MEMORY_MAX_CHARS} characters.");
        }
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(eid) = id.filter(|s| !s.trim().is_empty()) {
            let exists: Option<String> = tx.query_row("SELECT bot_id FROM bot_memories WHERE id = ?1", [eid], |r| r.get(0)).optional()?;
            if exists.as_deref() != Some(bot_id) {
                bail!("Memory not found: {eid}");
            }
            tx.execute(
                "UPDATE bot_memories SET scope = ?2, content = ?3, source = ?4, updated_at = ?5 WHERE id = ?1",
                params![eid, scope, content, source, now],
            )?;
            let row = MemoryRow {
                id: eid.into(),
                bot_id: bot_id.into(),
                scope: scope.into(),
                content: content.into(),
                source: source.into(),
                updated_at: now,
            };
            tx.commit()?;
            return Ok(row);
        }
        // Dedupe exact content within scope
        if let Some(dup) = tx
            .query_row(
                "SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories WHERE bot_id = ?1 AND scope = ?2 AND content = ?3",
                params![bot_id, scope, content],
                Self::parse_memory,
            )
            .optional()?
        {
            tx.commit()?;
            return Ok(dup);
        }
        let total: usize = tx.query_row("SELECT COUNT(*) FROM bot_memories WHERE bot_id = ?1", [bot_id], |r| r.get(0))?;
        if total >= MEMORY_MAX_TOTAL {
            bail!("Memory limit reached ({MEMORY_MAX_TOTAL}); delete outdated memories first.");
        }
        let in_scope: usize = tx.query_row("SELECT COUNT(*) FROM bot_memories WHERE bot_id = ?1 AND scope = ?2", params![bot_id, scope], |r| r.get(0))?;
        if in_scope >= MEMORY_MAX_SCOPE {
            bail!("Memory limit for this scope reached ({MEMORY_MAX_SCOPE}); delete outdated memories first.");
        }
        let new_id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        tx.execute(
            "INSERT INTO bot_memories (id, bot_id, scope, content, source, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![new_id, bot_id, scope, content, source, now],
        )?;
        tx.commit()?;
        Ok(MemoryRow {
            id: new_id,
            bot_id: bot_id.into(),
            scope: scope.into(),
            content: content.into(),
            source: source.into(),
            updated_at: now,
        })
    }

    pub fn delete_memory(&self, bot_id: &str, id: &str) -> Result<bool> {
        let c = self.db.lock().unwrap();
        let n = c.execute("DELETE FROM bot_memories WHERE id = ?1 AND bot_id = ?2", params![id, bot_id])?;
        Ok(n > 0)
    }

    // ---------- Bot inbox queue ----------

    pub fn add_inbox(&self, bot_id: &str, now: i64, data: &str) -> Result<i64> {
        let c = self.db.lock().unwrap();
        c.execute("INSERT INTO bot_inbox (bot_id, data, created_at) VALUES (?1, ?2, ?3)", params![bot_id, data, now])?;
        Ok(c.last_insert_rowid())
    }

    pub fn load_inbox(&self) -> Result<Vec<(i64, String, String)>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT id, bot_id, data FROM bot_inbox ORDER BY id")?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_inbox(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction()?;
        for id in ids {
            tx.execute("DELETE FROM bot_inbox WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---------- Built-in Instances ----------

    pub fn builtin_instances(&self) -> Result<Vec<BuiltinInstance>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT id, connector_id, name, config, enabled FROM builtin_instances ORDER BY id")?;
        let rows = st
            .query_map([], |r| {
                let raw: String = r.get(3)?;
                Ok(BuiltinInstance {
                    id: r.get(0)?,
                    connector_id: r.get(1)?,
                    name: r.get(2)?,
                    config: serde_json::from_str(&raw).unwrap_or_else(|_| json!({})),
                    enabled: r.get::<_, i64>(4)? != 0,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn save_builtin_instance(&self, inst: &BuiltinInstance) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO builtin_instances (id, connector_id, name, config, enabled) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![inst.id, inst.connector_id, inst.name, serde_json::to_string(&inst.config)?, inst.enabled as i64],
        )?;
        Ok(())
    }

    pub fn delete_builtin_instance(&self, id: &str) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute("DELETE FROM builtin_instances WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---------- External YCP Connectors & Bindings ----------

    fn parse_ext_connector(r: &rusqlite::Row) -> rusqlite::Result<ExternalConnectorRow> {
        let cmd_raw: String = r.get(6)?;
        let cfg_raw: String = r.get(8)?;
        Ok(ExternalConnectorRow {
            id: r.get(0)?,
            name: r.get(1)?,
            mode: r.get(2)?,
            enabled: r.get::<_, i64>(3)? != 0,
            token_hash: r.get(4)?,
            token_prefix: r.get(5)?,
            command: serde_json::from_str(&cmd_raw).unwrap_or_default(),
            cwd: r.get(7)?,
            config: serde_json::from_str(&cfg_raw).unwrap_or_else(|_| json!({})),
            manifest_dir: r.get(9)?,
            created_at: r.get(10)?,
            updated_at: r.get(11)?,
        })
    }

    pub fn external_connectors(&self) -> Result<Vec<ExternalConnectorRow>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, name, mode, enabled, token_hash, token_prefix, command_json, cwd, config_json, manifest_dir, created_at, updated_at \
             FROM external_connectors ORDER BY created_at",
        )?;
        let rows = st.query_map([], Self::parse_ext_connector)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn external_connector(&self, id: &str) -> Result<ExternalConnectorRow> {
        let c = self.db.lock().unwrap();
        c.query_row(
            "SELECT id, name, mode, enabled, token_hash, token_prefix, command_json, cwd, config_json, manifest_dir, created_at, updated_at \
             FROM external_connectors WHERE id = ?1",
            [id],
            Self::parse_ext_connector,
        )
        .optional()?
        .ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "connector.notFound", format!("Connector not found: {id}"))
                .param("id", id)
                .into()
        })
    }

    pub fn find_connector_by_token(&self, token: &str) -> Result<Option<ExternalConnectorRow>> {
        let hash = hash_token(token);
        let c = self.db.lock().unwrap();
        Ok(c.query_row(
            "SELECT id, name, mode, enabled, token_hash, token_prefix, command_json, cwd, config_json, manifest_dir, created_at, updated_at \
             FROM external_connectors WHERE token_hash = ?1",
            [hash],
            Self::parse_ext_connector,
        )
        .optional()?)
    }

    pub fn save_external_connector(&self, row: &ExternalConnectorRow) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO external_connectors \
             (id, name, mode, enabled, token_hash, token_prefix, command_json, cwd, config_json, manifest_dir, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                row.id,
                row.name,
                row.mode,
                row.enabled as i64,
                row.token_hash,
                row.token_prefix,
                serde_json::to_string(&row.command)?,
                row.cwd,
                serde_json::to_string(&row.config)?,
                row.manifest_dir,
                row.created_at,
                row.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_external_connector(&self, id: &str) -> Result<()> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM external_connectors WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM connector_bindings WHERE connector_id = ?1", [id])?;
        tx.execute("DELETE FROM ycp_outbox WHERE connector_id = ?1", [id])?;
        tx.execute("DELETE FROM kv WHERE ns = ?1", [format!("conn:{id}")])?;
        tx.commit()?;
        Ok(())
    }

    fn parse_binding(r: &rusqlite::Row) -> rusqlite::Result<ConnectorBindingRow> {
        let scopes_raw: String = r.get(4)?;
        let meta_raw: String = r.get(5)?;
        Ok(ConnectorBindingRow {
            id: r.get(0)?,
            connector_id: r.get(1)?,
            bot_id: r.get(2)?,
            enabled: r.get::<_, i64>(3)? != 0,
            scopes: serde_json::from_str(&scopes_raw).unwrap_or_default(),
            meta: serde_json::from_str(&meta_raw).unwrap_or_else(|_| json!({})),
            created_at: r.get(6)?,
        })
    }

    pub fn bindings_for_connector(&self, connector_id: &str) -> Result<Vec<ConnectorBindingRow>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, connector_id, bot_id, enabled, scopes_json, meta_json, created_at \
             FROM connector_bindings WHERE connector_id = ?1 ORDER BY created_at",
        )?;
        let rows = st.query_map([connector_id], Self::parse_binding)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn bindings_for_bot(&self, bot_id: &str) -> Result<Vec<ConnectorBindingRow>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, connector_id, bot_id, enabled, scopes_json, meta_json, created_at \
             FROM connector_bindings WHERE bot_id = ?1 ORDER BY created_at",
        )?;
        let rows = st.query_map([bot_id], Self::parse_binding)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn binding(&self, connector_id: &str, bot_id: &str) -> Result<Option<ConnectorBindingRow>> {
        let c = self.db.lock().unwrap();
        Ok(c.query_row(
            "SELECT id, connector_id, bot_id, enabled, scopes_json, meta_json, created_at \
             FROM connector_bindings WHERE connector_id = ?1 AND bot_id = ?2",
            params![connector_id, bot_id],
            Self::parse_binding,
        )
        .optional()?)
    }

    pub fn replace_connector_bindings(&self, connector_id: &str, bindings: &[ConnectorBindingRow]) -> Result<()> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM connector_bindings WHERE connector_id = ?1", [connector_id])?;
        for b in bindings {
            tx.execute(
                "INSERT INTO connector_bindings (id, connector_id, bot_id, enabled, scopes_json, meta_json, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    b.id,
                    connector_id,
                    b.bot_id,
                    b.enabled as i64,
                    serde_json::to_string(&b.scopes)?,
                    serde_json::to_string(&b.meta)?,
                    b.created_at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---------- Events ----------

    fn parse_event(r: &rusqlite::Row) -> rusqlite::Result<EventRow> {
        let att_raw: String = r.get(17)?;
        let meta_raw: String = r.get(18)?;
        let disp_s: String = r.get(20)?;
        Ok(EventRow {
            id: r.get(0)?,
            connector_id: r.get(1)?,
            bot_id: r.get(2)?,
            event_key: r.get(3)?,
            event_type: r.get(4)?,
            thread: r.get(5)?,
            channel_id: r.get(6)?,
            channel_type: r.get(7)?,
            channel_name: r.get(8)?,
            reply_to_id: r.get(9)?,
            is_thread_scoped: r.get::<_, i64>(10)? != 0,
            sender: r.get(11)?,
            sender_name: r.get(12)?,
            sender_role: r.get(13)?,
            addressed: r.get::<_, i64>(14)? != 0,
            text: r.get(15)?,
            url: r.get(16)?,
            attachments: serde_json::from_str(&att_raw).unwrap_or_default(),
            meta: serde_json::from_str(&meta_raw).unwrap_or_else(|_| json!({})),
            at: r.get(19)?,
            disposition: disp_s.parse().unwrap_or(EventDisposition::Queued),
            matched_rule_id: r.get(21)?,
            task_id: r.get(22)?,
            note: r.get(23)?,
        })
    }

    pub fn add_event_with_inbox(&self, e: &EventRow, inbox_json: Option<&str>, now: i64) -> Result<(bool, Option<i64>)> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO ycp_events \
             (id, connector_id, bot_id, event_key, event_type, thread, channel_id, channel_type, channel_name, \
              reply_to_id, is_thread_scoped, sender_id, sender_name, sender_role, addressed, text, url, \
              attachments_json, meta, at, disposition, matched_rule_id, task_id, note) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
            params![
                e.id,
                e.connector_id,
                e.bot_id,
                e.event_key,
                e.event_type,
                e.thread,
                e.channel_id,
                e.channel_type,
                e.channel_name,
                e.reply_to_id,
                e.is_thread_scoped as i64,
                e.sender,
                e.sender_name,
                e.sender_role,
                e.addressed as i64,
                e.text,
                e.url,
                serde_json::to_string(&e.attachments)?,
                serde_json::to_string(&e.meta)?,
                e.at,
                e.disposition.as_str(),
                e.matched_rule_id,
                e.task_id,
                e.note,
            ],
        )?;
        if n == 0 {
            tx.commit()?;
            return Ok((false, None));
        }
        let db_id = if let Some(raw) = inbox_json {
            tx.execute(
                "INSERT INTO bot_inbox (bot_id, data, created_at) VALUES (?1, ?2, ?3)",
                params![e.bot_id, raw, now],
            )?;
            Some(tx.last_insert_rowid())
        } else {
            None
        };
        tx.commit()?;
        Ok((true, db_id))
    }

    pub fn update_event(&self, e: &EventRow) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute(
            "UPDATE ycp_events SET disposition = ?2, task_id = ?3, note = ?4 WHERE id = ?1",
            params![e.id, e.disposition.as_str(), e.task_id, e.note],
        )?;
        Ok(())
    }

    /// Atomically transition an event's disposition from `from` to `to` without overwriting other states.
    /// Writes `note_if_empty` only when non-empty and the stored `note` is currently empty.
    pub fn transition_event_disposition(
        &self,
        bot_id: &str,
        event_id: &str,
        from: EventDisposition,
        to: EventDisposition,
        note_if_empty: Option<&str>,
    ) -> Result<bool> {
        let c = self.db.lock().unwrap();
        let note = note_if_empty.map(str::trim).unwrap_or("");
        let n = c.execute(
            "UPDATE ycp_events \
             SET disposition = ?3, \
                 note = CASE WHEN ?4 != '' AND note = '' THEN ?4 ELSE note END \
             WHERE id = ?1 AND bot_id = ?2 AND disposition = ?5",
            params![event_id, bot_id, to.as_str(), note, from.as_str()],
        )?;
        Ok(n > 0)
    }

    /// Transition every `queued` event for `bot_id` whose id is not in `keep_ids` to `target`
    /// inside a single transaction (used at startup to heal orphan historical/interrupted events).
    pub fn reconcile_orphan_queued_events(
        &self,
        bot_id: &str,
        keep_ids: &std::collections::HashSet<String>,
        target: EventDisposition,
    ) -> Result<usize> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<String> = {
            let mut st = tx.prepare("SELECT id FROM ycp_events WHERE bot_id = ?1 AND disposition = 'queued'")?;
            let rows = st
                .query_map([bot_id], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let mut updated = 0usize;
        for id in ids {
            if !keep_ids.contains(&id) {
                updated += tx.execute(
                    "UPDATE ycp_events SET disposition = ?2 WHERE id = ?1 AND bot_id = ?3 AND disposition = 'queued'",
                    params![id, target.as_str(), bot_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn update_event_with_inbox(&self, e: &EventRow, inbox_json: &str, now: i64) -> Result<i64> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE ycp_events SET disposition = ?2, task_id = ?3, note = ?4 WHERE id = ?1",
            params![e.id, e.disposition.as_str(), e.task_id, e.note],
        )?;
        tx.execute(
            "INSERT INTO bot_inbox (bot_id, data, created_at) VALUES (?1, ?2, ?3)",
            params![e.bot_id, inbox_json, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    pub fn event(&self, id: &str) -> Result<EventRow> {
        let c = self.db.lock().unwrap();
        c.query_row(
            "SELECT id, connector_id, bot_id, event_key, event_type, thread, channel_id, channel_type, channel_name, \
             reply_to_id, is_thread_scoped, sender_id, sender_name, sender_role, addressed, text, url, \
             attachments_json, meta, at, disposition, matched_rule_id, task_id, note FROM ycp_events WHERE id = ?1",
            [id],
            Self::parse_event,
        )
        .optional()?
        .ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "bots.eventNotFound", format!("Event not found: {id}"))
                .param("id", id)
                .into()
        })
    }

    pub fn events(&self, bot_id: &str, before: Option<i64>, limit: usize, disp: Option<EventDisposition>) -> Result<Vec<EventRow>> {
        let c = self.db.lock().unwrap();
        let mut sql = String::from(
            "SELECT id, connector_id, bot_id, event_key, event_type, thread, channel_id, channel_type, channel_name, \
             reply_to_id, is_thread_scoped, sender_id, sender_name, sender_role, addressed, text, url, \
             attachments_json, meta, at, disposition, matched_rule_id, task_id, note FROM ycp_events WHERE bot_id = ?1",
        );
        let mut idx = 2;
        if before.is_some() {
            sql.push_str(&format!(" AND at < ?{idx}"));
            idx += 1;
        }
        if disp.is_some() {
            sql.push_str(&format!(" AND disposition = ?{idx}"));
            idx += 1;
        }
        sql.push_str(&format!(" ORDER BY at DESC LIMIT ?{idx}"));
        let mut st = c.prepare(&sql)?;
        let rows = match (before, disp) {
            (Some(b), Some(d)) => st.query_map(params![bot_id, b, d.as_str(), limit as i64], Self::parse_event)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (Some(b), None) => st.query_map(params![bot_id, b, limit as i64], Self::parse_event)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (None, Some(d)) => st.query_map(params![bot_id, d.as_str(), limit as i64], Self::parse_event)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (None, None) => st.query_map(params![bot_id, limit as i64], Self::parse_event)?.collect::<std::result::Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    pub fn thread_events(&self, bot_id: &str, thread: &str, limit: usize) -> Result<Vec<EventRow>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, connector_id, bot_id, event_key, event_type, thread, channel_id, channel_type, channel_name, \
             reply_to_id, is_thread_scoped, sender_id, sender_name, sender_role, addressed, text, url, \
             attachments_json, meta, at, disposition, matched_rule_id, task_id, note FROM ycp_events \
             WHERE bot_id = ?1 AND thread = ?2 ORDER BY at DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![bot_id, thread, limit as i64], Self::parse_event)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Return recent events for a Bot since `since_ms` (newest first), capped at `limit`.
    pub fn events_since(&self, bot_id: &str, since_ms: i64, limit: usize) -> Result<Vec<EventRow>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, connector_id, bot_id, event_key, event_type, thread, channel_id, channel_type, channel_name, \
             reply_to_id, is_thread_scoped, sender_id, sender_name, sender_role, addressed, text, url, \
             attachments_json, meta, at, disposition, matched_rule_id, task_id, note FROM ycp_events \
             WHERE bot_id = ?1 AND at >= ?2 ORDER BY at DESC LIMIT ?3",
        )?;
        let rows = st
            .query_map(params![bot_id, since_ms, limit as i64], Self::parse_event)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Return the latest event timestamp (`at`) per connector id for directory status hints.
    pub fn last_event_at_by_connector(&self) -> Result<std::collections::HashMap<String, i64>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT connector_id, MAX(at) FROM ycp_events GROUP BY connector_id")?;
        let mut out = std::collections::HashMap::new();
        for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (cid, at) = row?;
            out.insert(cid, at);
        }
        Ok(out)
    }

    // ---------- Tasks ----------

    fn parse_task(r: &rusqlite::Row) -> rusqlite::Result<TaskRow> {
        let state_s: String = r.get(4)?;
        let eids: String = r.get(6)?;
        let threads: String = r.get(7)?;
        let wt: Option<String> = r.get(10)?;
        let spec: String = r.get(11)?;
        let rep: Option<String> = r.get(12)?;
        Ok(TaskRow {
            id: r.get(0)?,
            bot_id: r.get(1)?,
            host: r.get(2)?,
            session_id: r.get(3)?,
            state: state_s.parse().unwrap_or(TaskState::Queued),
            title: r.get(5)?,
            event_ids: serde_json::from_str(&eids).unwrap_or_default(),
            threads: serde_json::from_str(&threads).unwrap_or_default(),
            cwd: r.get(8)?,
            workspace: r.get(9)?,
            worktree: wt.and_then(|s| serde_json::from_str(&s).ok()),
            spec: serde_json::from_str(&spec).unwrap_or_else(|_| json!({})),
            last_report: rep.and_then(|s| serde_json::from_str(&s).ok()),
            hold: r.get::<_, i64>(13)? != 0,
            manual: r.get::<_, i64>(14)? != 0,
            created_at: r.get(15)?,
            started_at: r.get(16)?,
            ended_at: r.get(17)?,
            cleaned_at: r.get(18)?,
        })
    }

    const TASK_COLS: &'static str = "id, bot_id, host, session_id, state, title, event_ids, threads, cwd, workspace, worktree, spec, last_report, hold, manual, created_at, started_at, ended_at, cleaned_at";

    pub fn task(&self, id: &str) -> Result<TaskRow> {
        let c = self.db.lock().unwrap();
        let sql = format!("SELECT {} FROM tasks WHERE id = ?1", Self::TASK_COLS);
        c.query_row(&sql, [id], Self::parse_task).optional()?.ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "bots.taskNotFound", format!("Task not found: {id}"))
                .param("id", id)
                .into()
        })
    }

    pub fn tasks(&self, bot_id: Option<&str>, limit: usize) -> Result<Vec<TaskRow>> {
        let c = self.db.lock().unwrap();
        if let Some(b) = bot_id {
            let sql = format!("SELECT {} FROM tasks WHERE bot_id = ?1 ORDER BY created_at DESC LIMIT ?2", Self::TASK_COLS);
            let mut st = c.prepare(&sql)?;
            let rows = st.query_map(params![b, limit as i64], Self::parse_task)?.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let sql = format!("SELECT {} FROM tasks ORDER BY created_at DESC LIMIT ?1", Self::TASK_COLS);
            let mut st = c.prepare(&sql)?;
            let rows = st.query_map([limit as i64], Self::parse_task)?.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn active_tasks(&self) -> Result<Vec<TaskRow>> {
        let c = self.db.lock().unwrap();
        let sql = format!("SELECT {} FROM tasks WHERE state IN ('queued','working','needsYou','reviewing') ORDER BY created_at", Self::TASK_COLS);
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map([], Self::parse_task)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn untidy_tasks(&self) -> Result<Vec<TaskRow>> {
        let c = self.db.lock().unwrap();
        let sql = format!("SELECT {} FROM tasks WHERE state IN ('done','failed','stopped') AND cleaned_at IS NULL", Self::TASK_COLS);
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map([], Self::parse_task)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn ended_tasks_for_bot(
        &self,
        bot_id: &str,
        include_failed: bool,
        include_clean_records: bool,
    ) -> Result<Vec<TaskRow>> {
        let c = self.db.lock().unwrap();
        let states = if include_failed {
            "('done','failed','stopped')"
        } else {
            "('done','stopped')"
        };
        let resource_filter = if include_clean_records {
            ""
        } else {
            " AND (session_id IS NOT NULL OR worktree IS NOT NULL OR cleaned_at IS NULL)"
        };
        let sql = format!(
            "SELECT {} FROM tasks \
             WHERE bot_id = ?1 \
               AND state IN {states}{resource_filter} \
             ORDER BY COALESCE(ended_at, created_at) ASC",
            Self::TASK_COLS
        );
        let mut st = c.prepare(&sql)?;
        let rows = st
            .query_map([bot_id], Self::parse_task)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Return task IDs for `bot_id` that currently have at least one non-lifecycle `pending`
    /// interaction (e.g. `reply`, `send`, `tool`, `confirm`). Used to exclude blocked rows from
    /// auto-scan batch deletion so they cannot starve the 500-item batch cap.
    pub fn blocking_pending_interaction_task_ids(
        &self,
        bot_id: &str,
    ) -> Result<std::collections::HashSet<String>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(
            "SELECT DISTINCT task_id FROM interactions \
             WHERE bot_id = ?1 \
               AND task_id IS NOT NULL \
               AND state = 'pending' \
               AND kind NOT IN ('task_ready', 'task_decision', 'upgrade_worktree')",
        )?;
        let mut out = std::collections::HashSet::new();
        for row in st.query_map([bot_id], |r| r.get::<_, String>(0))? {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn non_terminal_session_ids(&self) -> Result<std::collections::HashSet<String>> {
        self.non_terminal_session_ids_excluding(None)
    }

    pub fn non_terminal_session_ids_excluding(
        &self,
        exclude_task_id: Option<&str>,
    ) -> Result<std::collections::HashSet<String>> {
        let c = self.db.lock().unwrap();
        let mut out = std::collections::HashSet::new();
        if let Some(tid) = exclude_task_id {
            let mut st = c.prepare(
                "SELECT session_id FROM tasks \
                 WHERE state NOT IN ('done','failed','stopped') \
                   AND session_id IS NOT NULL \
                   AND id != ?1",
            )?;
            for row in st.query_map([tid], |r| r.get::<_, String>(0))? {
                out.insert(row?);
            }
        } else {
            let mut st = c.prepare(
                "SELECT session_id FROM tasks \
                 WHERE state NOT IN ('done','failed','stopped') \
                   AND session_id IS NOT NULL",
            )?;
            for row in st.query_map([], |r| r.get::<_, String>(0))? {
                out.insert(row?);
            }
        }
        Ok(out)
    }

    pub fn tasks_since(&self, bot_id: &str, since_ms: i64) -> Result<u32> {
        let c = self.db.lock().unwrap();
        let n: u32 = c.query_row("SELECT COUNT(*) FROM tasks WHERE bot_id = ?1 AND created_at >= ?2", params![bot_id, since_ms], |r| r.get(0))?;
        Ok(n)
    }

    fn write_task_tx(tx: &rusqlite::Transaction, t: &TaskRow) -> Result<()> {
        tx.execute(
            "INSERT OR REPLACE INTO tasks (id, bot_id, host, session_id, state, title, event_ids, threads, cwd, workspace, worktree, spec, last_report, hold, manual, created_at, started_at, ended_at, cleaned_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            params![
                t.id,
                t.bot_id,
                t.host,
                t.session_id,
                t.state.as_str(),
                t.title,
                serde_json::to_string(&t.event_ids)?,
                serde_json::to_string(&t.threads)?,
                t.cwd,
                t.workspace,
                t.worktree.as_ref().map(serde_json::to_string).transpose()?,
                serde_json::to_string(&t.spec)?,
                t.last_report.as_ref().map(serde_json::to_string).transpose()?,
                t.hold as i64,
                t.manual as i64,
                t.created_at,
                t.started_at,
                t.ended_at,
                t.cleaned_at,
            ],
        )?;
        Ok(())
    }

    pub fn spawn(&self, t: &TaskRow, events: &[EventRow], ack: Option<&OutboxRow>) -> Result<()> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::write_task_tx(&tx, t)?;
        for e in events {
            tx.execute(
                "UPDATE ycp_events SET disposition = ?2, task_id = ?3, note = ?4 WHERE id = ?1",
                params![e.id, e.disposition.as_str(), e.task_id, e.note],
            )?;
        }
        if let Some(o) = ack {
            Self::insert_outbox_tx(&tx, o)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_task<R, F>(&self, id: &str, f: F) -> Result<Option<R>>
    where
        F: FnOnce(&mut TaskRow) -> Result<Option<R>>,
    {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = format!("SELECT {} FROM tasks WHERE id = ?1", Self::TASK_COLS);
        let Some(mut t) = tx.query_row(&sql, [id], Self::parse_task).optional()? else {
            return Ok(None);
        };
        let out = f(&mut t)?;
        if out.is_some() {
            Self::write_task_tx(&tx, &t)?;
        }
        tx.commit()?;
        Ok(out)
    }

    pub fn delete_task(&self, id: &str) -> Result<bool> {
        let c = self.db.lock().unwrap();
        let n = c.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        Ok(n > 0)
    }

    /// Atomically verify that an ended task row is terminal, fully cleaned (no active/prior
    /// sessions, no kept worktree), and free of pending interactions, then delete the task row
    /// along with its task-scoped attention & suggestions while nullifying historical references.
    pub fn delete_ended_task_atomic(
        &self,
        bot_id: &str,
        task_id: &str,
    ) -> Result<DeleteTaskRecordResult> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = format!("SELECT {} FROM tasks WHERE id = ?1", Self::TASK_COLS);
        let Some(row) = tx
            .query_row(&sql, [task_id], Self::parse_task)
            .optional()?
        else {
            tx.commit()?;
            return Ok(DeleteTaskRecordResult::NotFound);
        };
        if row.bot_id != bot_id {
            tx.commit()?;
            return Ok(DeleteTaskRecordResult::NotFound);
        }
        if !row.state.is_terminal() {
            tx.commit()?;
            return Ok(DeleteTaskRecordResult::NotTerminal(row.state));
        }
        if row.session_id.is_some() || row.has_uncleaned_prior_sessions() {
            tx.commit()?;
            return Ok(DeleteTaskRecordResult::HasUncleanedSessions);
        }
        if row.worktree.is_some() {
            tx.commit()?;
            return Ok(DeleteTaskRecordResult::HasKeptWorktree);
        }
        let has_pending: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM interactions WHERE bot_id = ?1 AND task_id = ?2 AND state = 'pending')",
            params![bot_id, task_id],
            |r| r.get(0),
        )?;
        if has_pending != 0 {
            tx.commit()?;
            return Ok(DeleteTaskRecordResult::HasPendingInteraction);
        }

        let deleted = tx.execute(
            "DELETE FROM tasks WHERE id = ?1 AND bot_id = ?2",
            params![task_id, bot_id],
        )?;
        if deleted == 0 {
            tx.commit()?;
            return Ok(DeleteTaskRecordResult::NotFound);
        }
        tx.execute(
            "DELETE FROM attention WHERE bot_id = ?1 AND task_id = ?2",
            params![bot_id, task_id],
        )?;
        let task_link = format!("task:{task_id}");
        tx.execute(
            "DELETE FROM bot_suggestions WHERE bot_id = ?1 AND link = ?2",
            params![bot_id, task_link],
        )?;
        tx.execute(
            "UPDATE ycp_events SET task_id = NULL WHERE bot_id = ?1 AND task_id = ?2",
            params![bot_id, task_id],
        )?;
        tx.execute(
            "UPDATE interactions SET task_id = NULL WHERE bot_id = ?1 AND task_id = ?2 AND state != 'pending'",
            params![bot_id, task_id],
        )?;
        tx.commit()?;
        Ok(DeleteTaskRecordResult::Deleted)
    }

    pub fn task_by_session(&self, session_id: &str) -> Result<Option<TaskRow>> {
        let c = self.db.lock().unwrap();
        let sql = format!("SELECT {} FROM tasks WHERE session_id = ?1 ORDER BY created_at DESC LIMIT 1", Self::TASK_COLS);
        Ok(c.query_row(&sql, [session_id], Self::parse_task).optional()?)
    }

    pub fn attach_event_to_task(&self, e: &EventRow, task_id: &str) -> Result<TaskRow> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = format!("SELECT {} FROM tasks WHERE id = ?1", Self::TASK_COLS);
        let mut t = tx.query_row(&sql, [task_id], Self::parse_task).optional()?.ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "bots.taskNotFound", format!("Task not found: {task_id}"))
                .param("id", task_id)
        })?;
        if !t.event_ids.contains(&e.id) {
            t.event_ids.push(e.id.clone());
        }
        if !e.thread.is_empty() && !t.threads.contains(&e.thread) {
            t.threads.push(e.thread.clone());
        }
        Self::write_task_tx(&tx, &t)?;
        tx.execute(
            "UPDATE ycp_events SET disposition = ?2, task_id = ?3, note = ?4 WHERE id = ?1",
            params![e.id, e.disposition.as_str(), Some(task_id), e.note],
        )?;
        tx.commit()?;
        Ok(t)
    }

    // ---------- Attention ----------

    pub fn add_attention(&self, a: &Attention) -> Result<()> {
        let c = self.db.lock().unwrap();
        let src = if a.task_id.is_some() {
            "task"
        } else if a.source.trim().is_empty() {
            "notify"
        } else {
            a.source.as_str()
        };
        c.execute(
            "INSERT INTO attention (id, bot_id, task_id, source, text, urgency, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![a.id, a.bot_id, a.task_id, src, a.text, a.urgency, a.at],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn insert_attention_raw(&self, a: &Attention) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute(
            "INSERT INTO attention (id, bot_id, task_id, source, text, urgency, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![a.id, a.bot_id, a.task_id, a.source, a.text, a.urgency, a.at],
        )?;
        Ok(())
    }

    pub fn attention(&self, bot_id: Option<&str>) -> Result<Vec<Attention>> {
        let c = self.db.lock().unwrap();
        let parse = |r: &rusqlite::Row| -> rusqlite::Result<Attention> {
            let task_id: Option<String> = r.get(2)?;
            let raw_source: String = r.get(3)?;
            let source = if task_id.is_some() {
                "task".to_string()
            } else if raw_source.trim().is_empty() {
                "notify".to_string()
            } else {
                raw_source
            };
            Ok(Attention {
                id: r.get(0)?,
                bot_id: r.get(1)?,
                task_id,
                source,
                text: r.get(4)?,
                urgency: r.get(5)?,
                at: r.get(6)?,
            })
        };
        if let Some(b) = bot_id {
            let mut st = c.prepare("SELECT id, bot_id, task_id, source, text, urgency, at FROM attention WHERE bot_id = ?1 AND resolved_at IS NULL ORDER BY at DESC")?;
            let rows = st.query_map([b], parse)?.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut st = c.prepare("SELECT id, bot_id, task_id, source, text, urgency, at FROM attention WHERE resolved_at IS NULL ORDER BY at DESC")?;
            let rows = st.query_map([], parse)?.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn resolve_attention(&self, id: Option<&str>, task_id: Option<&str>, now: i64) -> Result<usize> {
        let mut c = self.db.lock().unwrap();
        if id.is_some() && task_id.is_some() {
            let tx = c.transaction()?;
            let mut changed = 0usize;
            if let Some(id) = id {
                let trimmed = id.trim();
                if !trimmed.is_empty() {
                    changed += tx.execute(
                        "UPDATE attention SET resolved_at = ?2 WHERE id = ?1 AND resolved_at IS NULL",
                        params![trimmed, now],
                    )?;
                }
            }
            if let Some(tid) = task_id {
                let trimmed = tid.trim();
                if !trimmed.is_empty() {
                    changed += tx.execute(
                        "UPDATE attention SET resolved_at = ?2 WHERE task_id = ?1 AND resolved_at IS NULL",
                        params![trimmed, now],
                    )?;
                }
            }
            tx.commit()?;
            return Ok(changed);
        }
        let mut changed = 0usize;
        if let Some(id) = id {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                changed += c.execute(
                    "UPDATE attention SET resolved_at = ?2 WHERE id = ?1 AND resolved_at IS NULL",
                    params![trimmed, now],
                )?;
            }
        }
        if let Some(tid) = task_id {
            let trimmed = tid.trim();
            if !trimmed.is_empty() {
                changed += c.execute(
                    "UPDATE attention SET resolved_at = ?2 WHERE task_id = ?1 AND resolved_at IS NULL",
                    params![trimmed, now],
                )?;
            }
        }
        Ok(changed)
    }

    pub fn resolve_attention_ids(&self, ids: &[String], now: i64) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut seen = std::collections::HashSet::new();
        let mut unique: Vec<&str> = Vec::with_capacity(ids.len());
        for raw in ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                unique.push(trimmed);
            }
        }
        if unique.is_empty() {
            return Ok(0);
        }
        let mut c = self.db.lock().unwrap();
        let tx = c.transaction()?;
        let mut changed = 0usize;
        {
            let mut stmt = tx.prepare(
                "UPDATE attention SET resolved_at = ?2 WHERE id = ?1 AND resolved_at IS NULL",
            )?;
            for trimmed in unique {
                changed += stmt.execute(params![trimmed, now])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn resolve_bot_attention(&self, bot_id: &str, now: i64) -> Result<usize> {
        let c = self.db.lock().unwrap();
        let changed = c.execute(
            "UPDATE attention SET resolved_at = ?2 WHERE bot_id = ?1 AND resolved_at IS NULL",
            params![bot_id, now],
        )?;
        Ok(changed)
    }

    // ---------- Unified Interactions ----------

    const INTERACTION_COLS: &'static str = "id, bot_id, task_id, event_id, kind, state, title, summary, details, payload_json, options_json, allow_edit, allow_always, decision, option_id, edited_text, comment, resolved_by, result, external_refs_json, created_at, expires_at, resolved_at";

    fn parse_interaction(r: &rusqlite::Row) -> rusqlite::Result<InteractionRow> {
        let state_s: String = r.get(5)?;
        let payload_s: String = r.get(9)?;
        let opts_s: String = r.get(10)?;
        let refs_s: String = r.get(19)?;
        Ok(InteractionRow {
            id: r.get(0)?,
            bot_id: r.get(1)?,
            task_id: r.get(2)?,
            event_id: r.get(3)?,
            kind: r.get(4)?,
            state: state_s.parse().unwrap_or(InteractionState::Pending),
            title: r.get(6)?,
            summary: r.get(7)?,
            details: r.get(8)?,
            payload: serde_json::from_str(&payload_s).unwrap_or_else(|_| json!({})),
            options: serde_json::from_str(&opts_s).unwrap_or_default(),
            allow_edit: r.get::<_, i64>(11)? != 0,
            allow_always: r.get::<_, i64>(12)? != 0,
            decision: r.get(13)?,
            option_id: r.get(14)?,
            edited_text: r.get(15)?,
            comment: r.get(16)?,
            resolved_by: r.get(17)?,
            result: r.get(18)?,
            external_refs: serde_json::from_str(&refs_s).unwrap_or_default(),
            created_at: r.get(20)?,
            expires_at: r.get(21)?,
            resolved_at: r.get(22)?,
        })
    }

    pub fn save_interaction(&self, i: &InteractionRow) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO interactions \
             (id, bot_id, task_id, event_id, kind, state, title, summary, details, payload_json, options_json, \
              allow_edit, allow_always, decision, option_id, edited_text, comment, resolved_by, result, \
              external_refs_json, created_at, expires_at, resolved_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
            params![
                i.id,
                i.bot_id,
                i.task_id,
                i.event_id,
                i.kind,
                i.state.as_str(),
                i.title,
                i.summary,
                i.details,
                serde_json::to_string(&i.payload)?,
                serde_json::to_string(&i.options)?,
                i.allow_edit as i64,
                i.allow_always as i64,
                i.decision,
                i.option_id,
                i.edited_text,
                i.comment,
                i.resolved_by,
                i.result,
                serde_json::to_string(&i.external_refs)?,
                i.created_at,
                i.expires_at,
                i.resolved_at,
            ],
        )?;
        Ok(())
    }

    pub fn interaction(&self, id: &str) -> Result<InteractionRow> {
        let c = self.db.lock().unwrap();
        let sql = format!("SELECT {} FROM interactions WHERE id = ?1", Self::INTERACTION_COLS);
        c.query_row(&sql, [id], Self::parse_interaction).optional()?.ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "bots.interactionNotFound", format!("Interaction not found: {id}"))
                .param("id", id)
                .into()
        })
    }

    pub fn interactions(&self, bot_id: Option<&str>, state: Option<InteractionState>, limit: usize) -> Result<Vec<InteractionRow>> {
        let c = self.db.lock().unwrap();
        let mut sql = format!("SELECT {} FROM interactions WHERE 1=1", Self::INTERACTION_COLS);
        let mut idx = 1;
        if bot_id.is_some() {
            sql.push_str(&format!(" AND bot_id = ?{idx}"));
            idx += 1;
        }
        if state.is_some() {
            sql.push_str(&format!(" AND state = ?{idx}"));
            idx += 1;
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT ?{idx}"));
        let mut st = c.prepare(&sql)?;
        let rows = match (bot_id, state) {
            (Some(b), Some(s)) => st.query_map(params![b, s.as_str(), limit as i64], Self::parse_interaction)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (Some(b), None) => st.query_map(params![b, limit as i64], Self::parse_interaction)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (None, Some(s)) => st.query_map(params![s.as_str(), limit as i64], Self::parse_interaction)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (None, None) => st.query_map([limit as i64], Self::parse_interaction)?.collect::<std::result::Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    pub fn update_interaction_result(&self, id: &str, result: Option<&str>) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute("UPDATE interactions SET result = ?2 WHERE id = ?1", params![id, result])?;
        Ok(())
    }

    /// Return all `pending` interactions linked to `task_id` (optionally filtered by `kind`), oldest first.
    pub fn pending_interactions_for_task(&self, task_id: &str, kind: Option<&str>) -> Result<Vec<InteractionRow>> {
        let c = self.db.lock().unwrap();
        let rows = if let Some(k) = kind {
            let sql = format!(
                "SELECT {} FROM interactions WHERE task_id = ?1 AND state = 'pending' AND kind = ?2 ORDER BY created_at ASC",
                Self::INTERACTION_COLS
            );
            let mut st = c.prepare(&sql)?;
            let out = st
                .query_map(params![task_id, k], Self::parse_interaction)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        } else {
            let sql = format!(
                "SELECT {} FROM interactions WHERE task_id = ?1 AND state = 'pending' ORDER BY created_at ASC",
                Self::INTERACTION_COLS
            );
            let mut st = c.prepare(&sql)?;
            let out = st
                .query_map([task_id], Self::parse_interaction)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        };
        Ok(rows)
    }

    /// Return all event IDs referenced by any `pending` interaction (no row limit).
    /// Pass `Some(bot_id)` to scope to a single Bot, or `None` across all Bots.
    pub fn pending_interaction_event_ids(&self, bot_id: Option<&str>) -> Result<std::collections::HashSet<String>> {
        let c = self.db.lock().unwrap();
        let mut out = std::collections::HashSet::new();
        let mut collect_row = |eid: Option<String>, payload_s: String| {
            let payload: Value = serde_json::from_str(&payload_s).unwrap_or(Value::Null);
            let mut ids = Vec::new();
            collect_interaction_event_ids(eid.as_deref(), &payload, &mut ids);
            out.extend(ids);
        };
        if let Some(bid) = bot_id {
            let mut st = c.prepare("SELECT event_id, payload_json FROM interactions WHERE bot_id = ?1 AND state = 'pending'")?;
            for row in st.query_map([bid], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)))? {
                let (eid, payload_s) = row?;
                collect_row(eid, payload_s);
            }
        } else {
            let mut st = c.prepare("SELECT event_id, payload_json FROM interactions WHERE state = 'pending'")?;
            for row in st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)))? {
                let (eid, payload_s) = row?;
                collect_row(eid, payload_s);
            }
        }
        Ok(out)
    }

    pub fn expired_pending_interactions(&self, now: i64) -> Result<Vec<InteractionRow>> {
        let c = self.db.lock().unwrap();
        let sql = format!(
            "SELECT {} FROM interactions WHERE state = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?1 ORDER BY expires_at ASC",
            Self::INTERACTION_COLS
        );
        let mut st = c.prepare(&sql)?;
        let rows = st
            .query_map([now], Self::parse_interaction)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Atomically claim a `pending` interaction so concurrent clicks across App and Feishu cannot execute twice.
    pub fn claim_interaction(
        &self,
        id: &str,
        next: InteractionState,
        decision: &str,
        option_id: Option<&str>,
        edited_text: Option<&str>,
        comment: Option<&str>,
        resolved_by: &str,
        now: i64,
    ) -> Result<Option<InteractionRow>> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql_update = if next == InteractionState::Expired {
            "UPDATE interactions SET state = ?2, decision = ?3, option_id = ?4, edited_text = ?5, comment = ?6, resolved_by = ?7, resolved_at = ?8 \
             WHERE id = ?1 AND state = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?8"
        } else {
            "UPDATE interactions SET state = ?2, decision = ?3, option_id = ?4, edited_text = ?5, comment = ?6, resolved_by = ?7, resolved_at = ?8 \
             WHERE id = ?1 AND state = 'pending' AND (expires_at IS NULL OR expires_at > ?8)"
        };
        let n = tx.execute(
            sql_update,
            params![id, next.as_str(), decision, option_id, edited_text, comment, resolved_by, now],
        )?;
        if n == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let sql = format!("SELECT {} FROM interactions WHERE id = ?1", Self::INTERACTION_COLS);
        let row = tx.query_row(&sql, [id], Self::parse_interaction)?;
        tx.commit()?;
        Ok(Some(row))
    }

    pub fn expire_interaction(&self, id: &str, now: i64) -> Result<Option<InteractionRow>> {
        self.claim_interaction(id, InteractionState::Expired, "expired", None, None, None, "system", now)
    }

    pub fn record_interaction_external_ref(&self, outbox_id: &str, external_message_id: &str) -> Result<Vec<InteractionRow>> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pattern = format!("%\"{outbox_id}\"%");
        let sql = format!(
            "SELECT {} FROM interactions WHERE external_refs_json LIKE ?1",
            Self::INTERACTION_COLS
        );
        let mut st = tx.prepare(&sql)?;
        let rows: Vec<InteractionRow> = st
            .query_map([pattern], Self::parse_interaction)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(st);
        let mut updated = Vec::new();
        for mut row in rows {
            let mut changed = false;
            for r in &mut row.external_refs {
                if r.outbox_id == outbox_id {
                    r.external_message_id = Some(external_message_id.to_string());
                    changed = true;
                }
            }
            if changed {
                tx.execute(
                    "UPDATE interactions SET external_refs_json = ?2 WHERE id = ?1",
                    params![row.id, serde_json::to_string(&row.external_refs)?],
                )?;
                updated.push(row);
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    // ---------- Transactional Outbox (Lease & Ack) ----------

    const OUTBOX_COLS: &'static str = "id, idempotency_key, connector_id, bot_id, binding_id, action, target_json, payload_json, state, lease_token, lease_expires_at, attempts, error, external_message_id, next_at, created_at, updated_at";

    fn parse_outbox(r: &rusqlite::Row) -> rusqlite::Result<OutboxRow> {
        let t_raw: String = r.get(6)?;
        let p_raw: String = r.get(7)?;
        Ok(OutboxRow {
            id: r.get(0)?,
            idempotency_key: r.get(1)?,
            connector_id: r.get(2)?,
            bot_id: r.get(3)?,
            binding_id: r.get(4)?,
            action: r.get(5)?,
            target: serde_json::from_str(&t_raw).unwrap_or_default(),
            payload: serde_json::from_str(&p_raw).unwrap_or_default(),
            state: r.get(8)?,
            lease_token: r.get(9)?,
            lease_expires_at: r.get(10)?,
            attempts: r.get(11)?,
            error: r.get(12)?,
            external_message_id: r.get(13)?,
            next_at: r.get(14)?,
            created_at: r.get(15)?,
            updated_at: r.get(16)?,
        })
    }

    fn insert_outbox_tx(tx: &rusqlite::Transaction, o: &OutboxRow) -> Result<bool> {
        let n = tx.execute(
            "INSERT OR IGNORE INTO ycp_outbox \
             (id, idempotency_key, connector_id, bot_id, binding_id, action, target_json, payload_json, \
              state, lease_token, lease_expires_at, attempts, error, external_message_id, next_at, created_at, updated_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                o.id,
                o.idempotency_key,
                o.connector_id,
                o.bot_id,
                o.binding_id,
                o.action,
                serde_json::to_string(&o.target)?,
                serde_json::to_string(&o.payload)?,
                o.state,
                o.lease_token,
                o.lease_expires_at,
                o.attempts,
                o.error,
                o.external_message_id,
                o.next_at,
                o.created_at,
                o.updated_at,
            ],
        )?;
        Ok(n > 0)
    }

    pub fn outbox_add(&self, o: &OutboxRow) -> Result<bool> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction()?;
        let inserted = Self::insert_outbox_tx(&tx, o)?;
        tx.commit()?;
        Ok(inserted)
    }

    pub fn outbox_by_key(&self, key: &str) -> Result<OutboxRow> {
        let c = self.db.lock().unwrap();
        let sql = format!("SELECT {} FROM ycp_outbox WHERE idempotency_key = ?1", Self::OUTBOX_COLS);
        c.query_row(&sql, [key], Self::parse_outbox).optional()?.ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "connector.outboxNotFound", "Outbox item not found").into()
        })
    }

    pub fn outbox_get(&self, id: &str) -> Result<OutboxRow> {
        let c = self.db.lock().unwrap();
        let sql = format!("SELECT {} FROM ycp_outbox WHERE id = ?1", Self::OUTBOX_COLS);
        c.query_row(&sql, [id], Self::parse_outbox).optional()?.ok_or_else(|| {
            AppError::coded(error_codes::NOT_FOUND, "connector.outboxNotFound", "Outbox item not found").into()
        })
    }

    pub fn outbox_save(&self, o: &OutboxRow) -> Result<()> {
        let c = self.db.lock().unwrap();
        c.execute(
            "UPDATE ycp_outbox SET state=?2, lease_token=?3, lease_expires_at=?4, attempts=?5, error=?6, external_message_id=?7, next_at=?8, updated_at=?9 WHERE id=?1",
            params![o.id, o.state, o.lease_token, o.lease_expires_at, o.attempts, o.error, o.external_message_id, o.next_at, o.updated_at],
        )?;
        Ok(())
    }

    fn reclaim_expired_outbox_tx(
        tx: &rusqlite::Transaction,
        connector_id: Option<&str>,
        max_attempts: u32,
        now: i64,
    ) -> Result<usize> {
        let expired: Vec<(String, u32)> = if let Some(cid) = connector_id {
            let mut st = tx.prepare(
                "SELECT id, attempts FROM ycp_outbox \
                 WHERE connector_id = ?1 AND state = 'leased' AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?2",
            )?;
            let rows = st
                .query_map(params![cid, now], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        } else {
            let mut st = tx.prepare(
                "SELECT id, attempts FROM ycp_outbox \
                 WHERE state = 'leased' AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?1",
            )?;
            let rows = st
                .query_map([now], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        for (id, attempts) in &expired {
            if *attempts >= max_attempts {
                tx.execute(
                    "UPDATE ycp_outbox SET state = 'failed', lease_token = NULL, lease_expires_at = NULL, \
                     error = COALESCE(error, 'Delivery lease expired after maximum attempts'), updated_at = ?2 \
                     WHERE id = ?1",
                    params![id, now],
                )?;
            } else {
                let backoff_ms = (15_000i64 << attempts.saturating_sub(1).min(8)).min(3_600_000);
                let next_at = now + backoff_ms;
                tx.execute(
                    "UPDATE ycp_outbox SET state = 'pending', lease_token = NULL, lease_expires_at = NULL, \
                     next_at = ?2, error = COALESCE(error, 'Delivery lease expired'), updated_at = ?3 \
                     WHERE id = ?1",
                    params![id, next_at, now],
                )?;
            }
        }
        Ok(expired.len())
    }

    pub fn outbox_release_leases(&self, rows: &[OutboxRow], now: i64) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for row in rows {
            let Some(token) = row.lease_token.as_deref().filter(|t| !t.is_empty()) else {
                continue;
            };
            tx.execute(
                "UPDATE ycp_outbox SET state = 'pending', lease_token = NULL, lease_expires_at = NULL, attempts = MAX(0, attempts - 1), updated_at = ?3 \
                 WHERE id = ?1 AND state = 'leased' AND lease_token = ?2",
                params![row.id, token, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Reclaim expired leases and atomically lease up to `limit` due outbox rows for `connector_id`.
    pub fn outbox_lease(
        &self,
        connector_id: &str,
        bot_id: Option<&str>,
        limit: usize,
        lease_ms: i64,
        max_attempts: u32,
        now: i64,
    ) -> Result<Vec<OutboxRow>> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Reclaim expired leases first (enforcing max_attempts & exponential backoff)
        Self::reclaim_expired_outbox_tx(&tx, Some(connector_id), max_attempts, now)?;
        let mut rows: Vec<OutboxRow> = if let Some(bid) = bot_id {
            let sql = format!(
                "SELECT {} FROM ycp_outbox WHERE connector_id = ?1 AND bot_id = ?2 AND state = 'pending' AND next_at <= ?3 ORDER BY created_at ASC LIMIT ?4",
                Self::OUTBOX_COLS
            );
            let mut st = tx.prepare(&sql)?;
            let rows = st
                .query_map(params![connector_id, bid, now, limit as i64], Self::parse_outbox)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        } else {
            // Load connector bindings in the same transaction so binding-scoped rows whose binding
            // was disabled, removed, or lacks `outbox:write` are never leased when `botId` is omitted.
            let mut allowed_binding_ids = std::collections::HashSet::new();
            let mut allowed_bot_ids = std::collections::HashSet::new();
            let mut bound_bot_ids = std::collections::HashSet::new();
            {
                let mut bst = tx.prepare(
                    "SELECT id, bot_id, enabled, scopes_json FROM connector_bindings WHERE connector_id = ?1",
                )?;
                let mut b_rows = bst.query([connector_id])?;
                while let Some(br) = b_rows.next()? {
                    let bid: String = br.get(0)?;
                    let bot: String = br.get(1)?;
                    let enabled: i64 = br.get(2)?;
                    let scopes_raw: String = br.get(3)?;
                    let scopes: Vec<String> = serde_json::from_str(&scopes_raw).unwrap_or_default();
                    bound_bot_ids.insert(bot.clone());
                    if enabled != 0 && scopes.iter().any(|s| s == "outbox:write") {
                        allowed_binding_ids.insert(bid);
                        allowed_bot_ids.insert(bot);
                    }
                }
            }
            let sql = format!(
                "SELECT {} FROM ycp_outbox WHERE connector_id = ?1 AND state = 'pending' AND next_at <= ?2 ORDER BY created_at ASC",
                Self::OUTBOX_COLS
            );
            let mut st = tx.prepare(&sql)?;
            let mut q = st.query(params![connector_id, now])?;
            let mut picked = Vec::with_capacity(limit);
            while picked.len() < limit {
                let Some(r) = q.next()? else {
                    break;
                };
                let row = Self::parse_outbox(r)?;
                let permitted = match (
                    row.binding_id.as_deref().filter(|s| !s.is_empty()),
                    row.bot_id.as_deref().filter(|s| !s.is_empty()),
                ) {
                    (Some(bid), Some(bot)) => {
                        allowed_binding_ids.contains(bid) && allowed_bot_ids.contains(bot)
                    }
                    (Some(bid), None) => allowed_binding_ids.contains(bid),
                    (None, Some(bot)) => {
                        if matches!(row.action.as_str(), "notify" | "confirm" | "update") {
                            !bound_bot_ids.contains(bot) || allowed_bot_ids.contains(bot)
                        } else {
                            allowed_bot_ids.contains(bot)
                        }
                    }
                    (None, None) => true,
                };
                if permitted {
                    picked.push(row);
                }
            }
            picked
        };
        for row in &mut rows {
            let token = format!("ls_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            row.state = "leased".into();
            row.lease_token = Some(token);
            row.lease_expires_at = Some(now + lease_ms);
            row.attempts += 1;
            row.updated_at = now;
            tx.execute(
                "UPDATE ycp_outbox SET state='leased', lease_token=?2, lease_expires_at=?3, attempts=?4, updated_at=?5 WHERE id=?1",
                params![row.id, row.lease_token, row.lease_expires_at, row.attempts, now],
            )?;
        }
        tx.commit()?;
        Ok(rows)
    }

    pub fn outbox_ack(&self, connector_id: &str, outbox_id: &str, lease_token: &str, external_message_id: Option<&str>, now: i64) -> Result<bool> {
        let c = self.db.lock().unwrap();
        let n = c.execute(
            "UPDATE ycp_outbox SET state='sent', lease_token=NULL, lease_expires_at=NULL, error=NULL, external_message_id=COALESCE(?4, external_message_id), updated_at=?5 \
             WHERE id=?1 AND connector_id=?2 AND state='leased' AND lease_token=?3",
            params![outbox_id, connector_id, lease_token, external_message_id, now],
        )?;
        Ok(n > 0)
    }

    pub fn outbox_nack(
        &self,
        connector_id: &str,
        outbox_id: &str,
        lease_token: &str,
        disposition: &str,
        retry_after_sec: Option<u64>,
        error: &str,
        max_attempts: u32,
        now: i64,
    ) -> Result<Option<OutboxRow>> {
        if !matches!(disposition, "retryable" | "permanent" | "gone") {
            return Err(AppError::invalid_params(format!(
                "Invalid outbox nack disposition: {disposition}"
            ))
            .into());
        }
        let error = error.trim();
        if error.is_empty() {
            return Err(AppError::invalid_params("Outbox nack error must be non-empty").into());
        }
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = format!("SELECT {} FROM ycp_outbox WHERE id=?1 AND connector_id=?2 AND state='leased' AND lease_token=?3", Self::OUTBOX_COLS);
        let Some(mut row) = tx.query_row(&sql, params![outbox_id, connector_id, lease_token], Self::parse_outbox).optional()? else {
            tx.commit()?;
            return Ok(None);
        };
        row.lease_token = None;
        row.lease_expires_at = None;
        row.error = Some(error.chars().take(500).collect());
        row.updated_at = now;
        match disposition {
            "gone" => row.state = "gone".into(),
            "permanent" => row.state = "failed".into(),
            "retryable" => {
                if row.attempts >= max_attempts {
                    row.state = "failed".into();
                } else {
                    row.state = "pending".into();
                    let backoff_ms = retry_after_sec
                        .map(|s| (s as i64).clamp(1, 3600) * 1000)
                        .unwrap_or_else(|| (15_000i64 << row.attempts.saturating_sub(1).min(8)).min(3_600_000));
                    row.next_at = now + backoff_ms;
                }
            }
            _ => unreachable!(),
        }
        tx.execute(
            "UPDATE ycp_outbox SET state=?2, lease_token=NULL, lease_expires_at=NULL, error=?3, next_at=?4, updated_at=?5 WHERE id=?1",
            params![row.id, row.state, row.error, row.next_at, now],
        )?;
        tx.commit()?;
        Ok(Some(row))
    }

    pub fn outbox_extend(&self, connector_id: &str, outbox_id: &str, lease_token: &str, lease_ms: i64, now: i64) -> Result<Option<i64>> {
        let expires = now + lease_ms;
        let c = self.db.lock().unwrap();
        let n = c.execute(
            "UPDATE ycp_outbox SET lease_expires_at=?4, updated_at=?5 WHERE id=?1 AND connector_id=?2 AND state='leased' AND lease_token=?3",
            params![outbox_id, connector_id, lease_token, expires, now],
        )?;
        Ok((n > 0).then_some(expires))
    }

    pub fn outbox_reclaim_expired(&self, max_attempts: u32, now: i64) -> Result<usize> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = Self::reclaim_expired_outbox_tx(&tx, None, max_attempts, now)?;
        tx.commit()?;
        Ok(n)
    }

    pub fn outbox_pending_count(&self, connector_id: &str) -> Result<usize> {
        let c = self.db.lock().unwrap();
        let n: usize = c.query_row(
            "SELECT COUNT(*) FROM ycp_outbox WHERE connector_id=?1 AND state='pending'",
            [connector_id],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    pub fn outbox_due_connectors(&self, now: i64) -> Result<Vec<String>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT DISTINCT connector_id FROM ycp_outbox WHERE state='pending' AND next_at <= ?1")?;
        let rows = st.query_map([now], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn outbox_list(&self, connector_id: Option<&str>, bot_id: Option<&str>, limit: usize) -> Result<Vec<OutboxRow>> {
        let c = self.db.lock().unwrap();
        let mut sql = format!("SELECT {} FROM ycp_outbox WHERE 1=1", Self::OUTBOX_COLS);
        let mut idx = 1;
        if connector_id.is_some() {
            sql.push_str(&format!(" AND connector_id = ?{idx}"));
            idx += 1;
        }
        if bot_id.is_some() {
            sql.push_str(&format!(" AND bot_id = ?{idx}"));
            idx += 1;
        }
        sql.push_str(&format!(" ORDER BY created_at DESC LIMIT ?{idx}"));
        let mut st = c.prepare(&sql)?;
        let rows = match (connector_id, bot_id) {
            (Some(cid), Some(bid)) => st.query_map(params![cid, bid, limit as i64], Self::parse_outbox)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (Some(cid), None) => st.query_map(params![cid, limit as i64], Self::parse_outbox)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (None, Some(bid)) => st.query_map(params![bid, limit as i64], Self::parse_outbox)?.collect::<std::result::Result<Vec<_>, _>>()?,
            (None, None) => st.query_map([limit as i64], Self::parse_outbox)?.collect::<std::result::Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    pub fn outbox_retry(&self, id: &str, now: i64) -> Result<OutboxRow> {
        let c = self.db.lock().unwrap();
        let n = c.execute(
            "UPDATE ycp_outbox SET state='pending', attempts=0, error=NULL, lease_token=NULL, lease_expires_at=NULL, next_at=?2, updated_at=?2 WHERE id=?1 AND state IN ('failed', 'pending')",
            params![id, now],
        )?;
        if n == 0 {
            bail!("Outbox item cannot be retried (not found or already sent).");
        }
        drop(c);
        self.outbox_get(id)
    }

    // ---------- Routines ----------

    fn parse_run(r: &rusqlite::Row) -> rusqlite::Result<RoutineRun> {
        Ok(RoutineRun {
            id: r.get(0)?,
            bot_id: r.get(1)?,
            routine_id: r.get(2)?,
            name: r.get(3)?,
            state: r.get(4)?,
            manual: r.get::<_, i64>(5)? != 0,
            summary: r.get(6)?,
            started_at: r.get(7)?,
            ended_at: r.get(8)?,
        })
    }

    pub fn save_run(&self, r: &RoutineRun) -> Result<()> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO routine_runs (id, bot_id, routine_id, name, state, manual, summary, started_at, ended_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![r.id, r.bot_id, r.routine_id, r.name, r.state, r.manual as i64, r.summary, r.started_at, r.ended_at],
        )?;
        tx.execute(
            "DELETE FROM routine_runs WHERE bot_id=?1 AND routine_id=?2 AND state NOT IN ('queued', 'running') AND id NOT IN \
             (SELECT id FROM routine_runs WHERE bot_id=?1 AND routine_id=?2 ORDER BY started_at DESC LIMIT ?3)",
            params![r.bot_id, r.routine_id, RUNS_KEPT as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn run(&self, id: &str) -> Result<RoutineRun> {
        let c = self.db.lock().unwrap();
        c.query_row(
            "SELECT id, bot_id, routine_id, name, state, manual, summary, started_at, ended_at FROM routine_runs WHERE id=?1",
            [id],
            Self::parse_run,
        )
        .optional()?
        .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "bots.routineNotFound", "Routine run not found").into())
    }

    pub fn runs(&self, bot_id: &str, routine_id: Option<&str>, limit: usize) -> Result<Vec<RoutineRun>> {
        let c = self.db.lock().unwrap();
        if let Some(rid) = routine_id {
            let mut st = c.prepare(
                "SELECT id, bot_id, routine_id, name, state, manual, summary, started_at, ended_at FROM routine_runs WHERE bot_id=?1 AND routine_id=?2 ORDER BY started_at DESC LIMIT ?3",
            )?;
            let rows = st.query_map(params![bot_id, rid, limit as i64], Self::parse_run)?.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut st = c.prepare(
                "SELECT id, bot_id, routine_id, name, state, manual, summary, started_at, ended_at FROM routine_runs WHERE bot_id=?1 ORDER BY started_at DESC LIMIT ?2",
            )?;
            let rows = st.query_map(params![bot_id, limit as i64], Self::parse_run)?.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn has_active_routine_run(&self, bot_id: &str, routine_id: &str) -> Result<bool> {
        let c = self.db.lock().unwrap();
        let exists: i64 = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM routine_runs WHERE bot_id=?1 AND routine_id=?2 AND state IN ('queued','running'))",
            params![bot_id, routine_id],
            |r| r.get(0),
        )?;
        Ok(exists != 0)
    }

    pub fn open_runs(&self) -> Result<Vec<RoutineRun>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, bot_id, routine_id, name, state, manual, summary, started_at, ended_at FROM routine_runs WHERE state IN ('queued','running')",
        )?;
        let rows = st.query_map([], Self::parse_run)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---------- KV ----------

    pub fn kv_get(&self, ns: &str, k: &str) -> Result<Option<String>> {
        let c = self.db.lock().unwrap();
        Ok(c.query_row("SELECT v FROM kv WHERE ns=?1 AND k=?2", params![ns, k], |r| r.get(0)).optional()?)
    }

    pub fn kv_set(&self, ns: &str, k: &str, v: Option<&str>) -> Result<()> {
        let c = self.db.lock().unwrap();
        match v {
            Some(val) => {
                c.execute("INSERT OR REPLACE INTO kv (ns, k, v) VALUES (?1, ?2, ?3)", params![ns, k, val])?;
            }
            None => {
                c.execute("DELETE FROM kv WHERE ns=?1 AND k=?2", params![ns, k])?;
            }
        }
        Ok(())
    }

    // ---------- Look Around Suggestions ----------

    fn parse_suggestion(r: &rusqlite::Row<'_>) -> rusqlite::Result<SuggestionRow> {
        Ok(SuggestionRow {
            id: r.get(0)?,
            bot_id: r.get(1)?,
            dedupe_key: r.get(2)?,
            source: r.get(3)?,
            title: r.get(4)?,
            why: r.get(5)?,
            draft_prompt: r.get(6)?,
            link: r.get(7)?,
            status: r.get(8)?,
            created_at: r.get(9)?,
            updated_at: r.get(10)?,
            expires_at: r.get(11)?,
        })
    }

    /// Upsert a Look Around suggestion with expiry pruning, 30-day dismissal suppression,
    /// 24-hour started suppression, and max-5 open cap per Bot.
    pub fn upsert_suggestion(&self, row: &SuggestionRow, now: i64) -> Result<Option<SuggestionRow>> {
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Prune expired open suggestions first so stale rows do not consume the max-5 cap.
        tx.execute(
            "DELETE FROM bot_suggestions WHERE bot_id=?1 AND status='open' AND expires_at <= ?2",
            params![row.bot_id, now],
        )?;
        let dismiss_cutoff = now - 30 * 86_400_000;
        let dismissed: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_suggestions WHERE bot_id=?1 AND dedupe_key=?2 AND status='dismissed' AND updated_at >= ?3)",
            params![row.bot_id, row.dedupe_key, dismiss_cutoff],
            |r| r.get(0),
        )?;
        if dismissed != 0 {
            tx.commit()?;
            return Ok(None);
        }
        let started_cutoff = now - 86_400_000;
        let started: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_suggestions WHERE bot_id=?1 AND dedupe_key=?2 AND status='started' AND updated_at >= ?3)",
            params![row.bot_id, row.dedupe_key, started_cutoff],
            |r| r.get(0),
        )?;
        if started != 0 {
            tx.commit()?;
            return Ok(None);
        }

        let existing_open: Option<(String, i64)> = tx
            .query_row(
                "SELECT id, created_at FROM bot_suggestions WHERE bot_id=?1 AND dedupe_key=?2 AND status='open' ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![row.bot_id, row.dedupe_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let saved = if let Some((id, created_at)) = existing_open {
            tx.execute(
                "UPDATE bot_suggestions SET source=?2, title=?3, why=?4, draft_prompt=?5, link=?6, updated_at=?7, expires_at=?8 WHERE id=?1",
                params![id, row.source, row.title, row.why, row.draft_prompt, row.link, now, row.expires_at],
            )?;
            SuggestionRow {
                id,
                created_at,
                updated_at: now,
                ..row.clone()
            }
        } else {
            tx.execute(
                "INSERT INTO bot_suggestions (id, bot_id, dedupe_key, source, title, why, draft_prompt, link, status, created_at, updated_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', ?9, ?10, ?11)",
                params![
                    row.id,
                    row.bot_id,
                    row.dedupe_key,
                    row.source,
                    row.title,
                    row.why,
                    row.draft_prompt,
                    row.link,
                    row.created_at,
                    now,
                    row.expires_at
                ],
            )?;
            tx.execute(
                "DELETE FROM bot_suggestions WHERE id IN (
                    SELECT id FROM bot_suggestions WHERE bot_id=?1 AND status='open'
                    ORDER BY updated_at DESC, rowid DESC LIMIT -1 OFFSET 5
                )",
                params![row.bot_id],
            )?;
            SuggestionRow {
                status: "open".into(),
                updated_at: now,
                ..row.clone()
            }
        };
        tx.commit()?;
        Ok(Some(saved))
    }

    pub fn open_suggestions(&self, bot_id: Option<&str>, now: i64) -> Result<Vec<SuggestionRow>> {
        let c = self.db.lock().unwrap();
        let rows = if let Some(bid) = bot_id {
            let mut st = c.prepare(
                "SELECT id, bot_id, dedupe_key, source, title, why, draft_prompt, link, status, created_at, updated_at, expires_at
                 FROM bot_suggestions WHERE bot_id=?1 AND status='open' AND expires_at > ?2 ORDER BY updated_at DESC, rowid DESC LIMIT 20",
            )?;
            let out = st
                .query_map(params![bid, now], Self::parse_suggestion)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        } else {
            let mut st = c.prepare(
                "SELECT id, bot_id, dedupe_key, source, title, why, draft_prompt, link, status, created_at, updated_at, expires_at
                 FROM bot_suggestions WHERE status='open' AND expires_at > ?1 ORDER BY updated_at DESC, rowid DESC LIMIT 50",
            )?;
            let out = st
                .query_map(params![now], Self::parse_suggestion)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        };
        Ok(rows)
    }

    pub fn count_open_suggestions(&self, bot_id: &str, now: i64) -> Result<u32> {
        let c = self.db.lock().unwrap();
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM bot_suggestions WHERE bot_id=?1 AND status='open' AND expires_at > ?2",
            params![bot_id, now],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    }

    pub fn set_suggestion_status(&self, id: &str, status: &str, now: i64) -> Result<Option<SuggestionRow>> {
        let c = self.db.lock().unwrap();
        let n = c.execute(
            "UPDATE bot_suggestions SET status=?2, updated_at=?3 WHERE id=?1",
            params![id, status, now],
        )?;
        if n == 0 {
            return Ok(None);
        }
        Ok(c.query_row(
            "SELECT id, bot_id, dedupe_key, source, title, why, draft_prompt, link, status, created_at, updated_at, expires_at
             FROM bot_suggestions WHERE id=?1",
            params![id],
            Self::parse_suggestion,
        )
        .optional()?)
    }

    pub fn prune_expired_suggestions(&self, now: i64) -> Result<usize> {
        let c = self.db.lock().unwrap();
        let dismiss_cutoff = now - 30 * 86_400_000;
        let a = c.execute(
            "DELETE FROM bot_suggestions WHERE status='open' AND expires_at <= ?1",
            params![now],
        )?;
        let b = c.execute(
            "DELETE FROM bot_suggestions WHERE status!='open' AND updated_at < ?1",
            params![dismiss_cutoff],
        )?;
        Ok(a + b)
    }

    // ---------- Telemetry Retention Pruning ----------

    /// Prune expired terminal telemetry rows (`ycp_events`, `routine_runs`, and `interactions`)
    /// in bounded batches while strictly preserving all active, in-flight, and pending records:
    /// - `ycp_events`: never deletes `queued` or `held` events, events referenced by any `pending`
    ///   interaction (`event_id` or `payload.args.event_ids`), or events linked to a non-terminal task
    ///   (`ycp_events.task_id` or `tasks.event_ids`).
    /// - `routine_runs`: never deletes `queued` or `running` runs.
    /// - `interactions`: never deletes `pending` interactions.
    pub fn prune_telemetry(&self, now_ms: i64, policy: &RetentionPolicy) -> Result<PruneReport> {
        if policy.batch_limit == 0 {
            return Ok(PruneReport::default());
        }
        let batch_limit = i64::try_from(policy.batch_limit).unwrap_or(i64::MAX);
        let cutoff = |days: u32| -> Option<i64> {
            if days == 0 {
                None
            } else {
                Some(now_ms.saturating_sub(i64::from(days).saturating_mul(MS_PER_DAY)))
            }
        };

        let event_cutoff = cutoff(policy.event_retention_days);
        let run_cutoff = cutoff(policy.run_retention_days);
        let interaction_cutoff = cutoff(policy.interaction_retention_days);

        if event_cutoff.is_none() && run_cutoff.is_none() && interaction_cutoff.is_none() {
            return Ok(PruneReport::default());
        }

        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut report = PruneReport::default();

        if let Some(ev_cutoff) = event_cutoff {
            // Collect event IDs referenced by any pending interaction (including multi-event
            // `payload.args.event_ids`) or by any non-terminal task's `event_ids` JSON array.
            let mut protected_event_ids = std::collections::HashSet::new();
            {
                let mut st = tx.prepare(
                    "SELECT event_id, payload_json FROM interactions WHERE state = 'pending'",
                )?;
                let mut rows = st.query([])?;
                while let Some(r) = rows.next()? {
                    let eid: Option<String> = r.get(0)?;
                    let payload_s: String = r.get(1)?;
                    let payload: Value = serde_json::from_str(&payload_s).unwrap_or(Value::Null);
                    let mut ids = Vec::new();
                    collect_interaction_event_ids(eid.as_deref(), &payload, &mut ids);
                    protected_event_ids.extend(ids);
                }
            }
            {
                let mut st = tx.prepare(
                    "SELECT event_ids FROM tasks WHERE state NOT IN ('done', 'failed', 'stopped')",
                )?;
                let mut rows = st.query([])?;
                while let Some(r) = rows.next()? {
                    let raw: String = r.get(0)?;
                    if let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw) {
                        for id in ids {
                            let trimmed = id.trim();
                            if !trimmed.is_empty() {
                                protected_event_ids.insert(trimmed.to_string());
                            }
                        }
                    }
                }
            }

            let mut to_delete: Vec<String> = Vec::with_capacity(policy.batch_limit.min(1024));
            {
                let mut st = tx.prepare(
                    "SELECT e.id FROM ycp_events e \
                     WHERE e.at < ?1 \
                       AND e.disposition NOT IN ('queued', 'held') \
                       AND NOT EXISTS ( \
                           SELECT 1 FROM interactions i \
                           WHERE i.state = 'pending' AND i.event_id = e.id \
                       ) \
                       AND NOT EXISTS ( \
                           SELECT 1 FROM tasks t \
                           WHERE t.id = e.task_id AND t.state NOT IN ('done', 'failed', 'stopped') \
                       ) \
                     ORDER BY e.at ASC, e.rowid ASC",
                )?;
                let mut rows = st.query(params![ev_cutoff])?;
                while to_delete.len() < policy.batch_limit {
                    let Some(r) = rows.next()? else {
                        break;
                    };
                    let id: String = r.get(0)?;
                    if !protected_event_ids.contains(&id) {
                        to_delete.push(id);
                    }
                }
            }

            if !to_delete.is_empty() {
                let mut del_st = tx.prepare("DELETE FROM ycp_events WHERE id = ?1")?;
                for id in &to_delete {
                    report.events_deleted += del_st.execute(params![id])?;
                }
            }
        }

        if let Some(r_cutoff) = run_cutoff {
            report.runs_deleted = tx.execute(
                "DELETE FROM routine_runs \
                 WHERE id IN ( \
                     SELECT id FROM routine_runs \
                     WHERE state NOT IN ('queued', 'running') \
                       AND COALESCE(ended_at, started_at) < ?1 \
                     ORDER BY COALESCE(ended_at, started_at) ASC, rowid ASC \
                     LIMIT ?2 \
                 )",
                params![r_cutoff, batch_limit],
            )?;
        }

        if let Some(i_cutoff) = interaction_cutoff {
            report.interactions_deleted = tx.execute(
                "DELETE FROM interactions \
                 WHERE id IN ( \
                     SELECT id FROM interactions \
                     WHERE state != 'pending' \
                       AND COALESCE(resolved_at, created_at) < ?1 \
                     ORDER BY COALESCE(resolved_at, created_at) ASC, rowid ASC \
                     LIMIT ?2 \
                 )",
                params![i_cutoff, batch_limit],
            )?;
        }

        tx.commit()?;
        Ok(report)
    }

    // ---------- Stats ----------

    pub fn stats_events_since(&self, bot_id: &str, since_ms: i64) -> Result<Vec<(i64, String)>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT at, disposition FROM ycp_events WHERE bot_id=?1 AND at >= ?2")?;
        let rows = st.query_map(params![bot_id, since_ms], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn stats_tasks_since(&self, bot_id: &str, since_ms: i64) -> Result<Vec<(i64, String)>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT created_at, state FROM tasks WHERE bot_id=?1 AND created_at >= ?2")?;
        let rows = st.query_map(params![bot_id, since_ms], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbox_release_leases_checks_lease_token_and_decrements_atomically() {
        let store = Store::open_memory().unwrap();
        let now = 1_700_000_000_000i64;
        let row = OutboxRow {
            id: "ob_1".into(),
            idempotency_key: "k_1".into(),
            connector_id: "c_1".into(),
            action: "notify".into(),
            state: "leased".into(),
            lease_token: Some("tok_real".into()),
            lease_expires_at: Some(now + 60_000),
            attempts: 3,
            next_at: now,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        store.outbox_add(&row).unwrap();

        // Wrong token or empty/None token must NOT release the lease
        let wrong = OutboxRow {
            lease_token: Some("tok_stale".into()),
            attempts: 1,
            ..row.clone()
        };
        let empty = OutboxRow {
            lease_token: Some(String::new()),
            ..row.clone()
        };
        let none = OutboxRow {
            lease_token: None,
            ..row.clone()
        };
        store.outbox_release_leases(&[wrong, empty, none], now + 100).unwrap();
        let after_wrong = store.outbox_get("ob_1").unwrap();
        assert_eq!(after_wrong.state, "leased");
        assert_eq!(after_wrong.lease_token.as_deref(), Some("tok_real"));
        assert_eq!(after_wrong.attempts, 3);

        // Matching token releases the lease and decrements DB attempts (3 -> 2), ignoring stale in-memory attempts
        let stale_attempts = OutboxRow {
            attempts: 99,
            ..row.clone()
        };
        store.outbox_release_leases(&[stale_attempts], now + 200).unwrap();
        let after_ok = store.outbox_get("ob_1").unwrap();
        assert_eq!(after_ok.state, "pending");
        assert!(after_ok.lease_token.is_none());
        assert_eq!(after_ok.attempts, 2);
    }

    #[test]
    fn save_run_retention_never_deletes_active_queued_or_running_runs() {
        let store = Store::open_memory().unwrap();
        let base = 1_700_000_000_000i64;
        store
            .save_run(&RoutineRun {
                id: "run_active".into(),
                bot_id: "b1".into(),
                routine_id: "r1".into(),
                name: "Daily".into(),
                state: "running".into(),
                started_at: base,
                ..Default::default()
            })
            .unwrap();
        for i in 1..=25 {
            store
                .save_run(&RoutineRun {
                    id: format!("run_skip_{i}"),
                    bot_id: "b1".into(),
                    routine_id: "r1".into(),
                    name: "Daily".into(),
                    state: "skipped".into(),
                    started_at: base + i * 1000,
                    ended_at: Some(base + i * 1000),
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(store.has_active_routine_run("b1", "r1").unwrap());
        assert_eq!(store.run("run_active").unwrap().state, "running");
    }

    #[test]
    fn upsert_suggestion_prunes_expired_breaks_ties_and_suppresses_recent_started() {
        let store = Store::open_memory().unwrap();
        let now = 1_700_000_000_000i64;
        let mk = |id: &str, key: &str, exp: i64| SuggestionRow {
            id: id.into(),
            bot_id: "b1".into(),
            dedupe_key: key.into(),
            source: "system".into(),
            title: format!("Title {id}"),
            why: "Because".into(),
            draft_prompt: "Do it".into(),
            link: None,
            status: "open".into(),
            created_at: now,
            updated_at: now,
            expires_at: exp,
        };

        // Insert 5 expired suggestions, then 6 valid suggestions at the exact same timestamp `now`
        for i in 0..5 {
            store.upsert_suggestion(&mk(&format!("exp_{i}"), &format!("k_exp_{i}"), now - 1), now - 100).unwrap();
        }
        for i in 1..=6 {
            store.upsert_suggestion(&mk(&format!("s_{i}"), &format!("k_{i}"), now + 60_000), now).unwrap();
        }
        let open = store.open_suggestions(Some("b1"), now).unwrap();
        assert_eq!(open.len(), 5);
        // Tie-breaker `rowid DESC` must keep the newest (s_6) and drop the oldest (s_1)
        assert!(open.iter().any(|r| r.id == "s_6"));
        assert!(!open.iter().any(|r| r.id == "s_1"));

        // Marking a suggestion as 'started' suppresses re-insertion within 24h
        store.set_suggestion_status("s_6", "started", now + 1000).unwrap();
        assert!(
            store
                .upsert_suggestion(&mk("s_6_dup", "k_6", now + 120_000), now + 2000)
                .unwrap()
                .is_none()
        );
        // After 24h, it may be suggested again
        assert!(
            store
                .upsert_suggestion(&mk("s_6_later", "k_6", now + 90_000_000), now + 86_402_000)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn outbox_nack_validates_disposition_and_non_empty_error_and_wal_pragmas() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("bots.db");
        let store = Store::open(&db_path).unwrap();
        {
            let c = store.db.lock().unwrap();
            let sync_mode: i64 = c.query_row("PRAGMA synchronous;", [], |r| r.get(0)).unwrap();
            assert_eq!(sync_mode, 1, "WAL store should use PRAGMA synchronous=NORMAL (1)");
            let journal: String = c.query_row("PRAGMA journal_mode;", [], |r| r.get(0)).unwrap();
            assert_eq!(journal.to_ascii_lowercase(), "wal");
        }

        let now = 1_700_000_000_000i64;
        store
            .outbox_add(&OutboxRow {
                id: "ob_val_1".into(),
                idempotency_key: "idem_val_1".into(),
                connector_id: "c1".into(),
                action: "reply".into(),
                state: "pending".into(),
                next_at: 0,
                created_at: now,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        let leased = store.outbox_lease("c1", None, 10, 60_000, 8, now).unwrap();
        assert_eq!(leased.len(), 1);
        let tok = leased[0].lease_token.clone().unwrap();

        assert!(store
            .outbox_nack("c1", "ob_val_1", &tok, "perm", None, "bad disp", 8, now + 10)
            .is_err());
        assert!(store
            .outbox_nack("c1", "ob_val_1", &tok, "", None, "empty disp", 8, now + 10)
            .is_err());
        assert!(store
            .outbox_nack("c1", "ob_val_1", &tok, "retryable", None, "", 8, now + 10)
            .is_err());
        assert!(store
            .outbox_nack("c1", "ob_val_1", &tok, "retryable", None, "   ", 8, now + 10)
            .is_err());

        // Row remains leased after rejected nacks.
        let still_leased = store.outbox_get("ob_val_1").unwrap();
        assert_eq!(still_leased.state, "leased");
        assert_eq!(still_leased.lease_token.as_deref(), Some(tok.as_str()));

        // Valid disposition + non-empty error succeeds.
        let nacked = store
            .outbox_nack("c1", "ob_val_1", &tok, "gone", None, "message deleted", 8, now + 20)
            .unwrap()
            .expect("valid nack should update leased row");
        assert_eq!(nacked.state, "gone");
        assert_eq!(nacked.error.as_deref(), Some("message deleted"));
    }
}
