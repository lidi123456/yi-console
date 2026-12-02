//! Local database of the desktop app's Bots (`<app data>/bots.db`).

use crate::config::{BotConfig, PromptSections, Sop, SopHistory};
use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Mutex;
use yi_proto::{error_codes, AppError};

/// Disposition of an incoming trigger event recorded in `trigger_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventDisposition {
    Filtered,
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

/// Lifecycle state of a Bot task persisted in `tasks`.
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
        match self {
            Self::Queued | Self::Working | Self::NeedsYou | Self::Reviewing => true,
            Self::Ready | Self::Failed | Self::Done | Self::Stopped => false,
        }
    }

    pub const fn is_in_flight(self) -> bool {
        match self {
            Self::Working | Self::NeedsYou | Self::Reviewing => true,
            Self::Queued | Self::Ready | Self::Failed | Self::Done | Self::Stopped => false,
        }
    }

    pub const fn is_terminal(self) -> bool {
        match self {
            Self::Done | Self::Failed | Self::Stopped => true,
            Self::Queued | Self::Working | Self::NeedsYou | Self::Reviewing | Self::Ready => false,
        }
    }

    pub const fn can_reopen(self) -> bool {
        match self {
            Self::Ready | Self::NeedsYou | Self::Reviewing => true,
            Self::Queued | Self::Working | Self::Failed | Self::Done | Self::Stopped => false,
        }
    }

    pub const fn can_bot_close(self) -> bool {
        match self {
            Self::Working | Self::NeedsYou | Self::Reviewing | Self::Ready => true,
            Self::Queued | Self::Failed | Self::Done | Self::Stopped => false,
        }
    }

    pub const fn accepts_messages(self) -> bool {
        match self {
            Self::Queued | Self::Working | Self::NeedsYou | Self::Reviewing | Self::Ready => true,
            Self::Failed | Self::Done | Self::Stopped => false,
        }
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

/// Decision state of a drafted outgoing approval in `approvals`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalState {
    #[default]
    Pending,
    Approved,
    Rejected,
    Expired,
}

impl ApprovalState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }
}

impl fmt::Display for ApprovalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApprovalState {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "expired" => Ok(Self::Expired),
            _ => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.invalidApprovalState",
                format!("Invalid approval state: {s}"),
            )
            .param("state", s)
            .into()),
        }
    }
}

pub struct Store {
    db: Mutex<Connection>,
}

/// Where a Bot's own session lives
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRef {
    pub host: String,
    pub session_id: String,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRevision {
    pub revision: u32,
    pub base_revision: u32,
    pub sections: PromptSections,
    #[serde(default)]
    pub sops: Vec<Sop>,
    /// form / ai / bot / create / restore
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

/// Durable memory entry scoped either globally (`scope == ""`) or to a canonical workspace (`"<host>:<cwd>"`)
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRow {
    pub id: String,
    pub bot_id: String,
    #[serde(default)]
    pub scope: String,
    pub content: String,
    /// Derived by the engine only: owner / review / task / bot
    #[serde(default)]
    pub source: String,
    pub updated_at: i64,
}

pub const MEMORY_MAX_TOTAL: usize = 80;
pub const MEMORY_MAX_SCOPE: usize = 40;
pub const MEMORY_MAX_CHARS: usize = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    pub id: String,
    #[serde(alias = "pluginId")]
    pub connector_id: String,
    pub name: String,
    /// Secrets in plain text, like the hosts' MCP env; redacted before it leaves the engine
    pub config: Value,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRow {
    pub id: String,
    pub instance_id: String,
    pub bot_id: String,
    pub key: String,
    pub thread: String,
    pub sender: String,
    #[serde(default)]
    pub sender_name: String,
    pub sender_bot: bool,
    pub addressed: bool,
    pub text: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub meta: Value,
    pub at: i64,
    /// filtered / held / observed / queued / delivered / attached / ignored / spawned
    pub disposition: EventDisposition,
    #[serde(default)]
    pub task_id: Option<String>,
    /// Why it was filtered / ignored, or what observe mode would have done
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
    /// queued / working / needsYou / reviewing / ready / failed / done / stopped
    pub state: TaskState,
    pub title: String,
    #[serde(default)]
    pub event_ids: Vec<String>,
    #[serde(default)]
    pub threads: Vec<String>,
    /// Directory the task works in (the worktree if one was made)
    #[serde(default)]
    pub cwd: String,
    /// The workspace directory it came from
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub worktree: Option<Value>,
    /// Tool, model, effort, note and brief the task was spawned with
    #[serde(default)]
    pub spec: Value,
    #[serde(default)]
    pub last_report: Option<Value>,
    /// Stopped by a person: nothing restarts it automatically
    #[serde(default)]
    pub hold: bool,
    /// A person spoke in the task: Bot instructions wait until it is handed back
    #[serde(default)]
    pub manual: bool,
    /// History position up to which offline `yi_task` calls were caught up
    #[serde(default)]
    pub seen_seq: i64,
    pub created_at: i64,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub ended_at: Option<i64>,
    /// When the session (and a clean worktree) of the ended task were removed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleaned_at: Option<i64>,
}

impl TaskRow {
    pub fn active(&self) -> bool {
        self.state.is_active()
    }

    /// A `kind: connector` task (`spawn_task`): builds a Yi Console connector in a scratch directory
    pub fn is_connector(&self) -> bool {
        matches!(self.spec["kind"].as_str(), Some("connector" | "plugin"))
    }

    pub fn mode(&self) -> &str {
        match self.spec["mode"].as_str() {
            Some(m @ ("worktree" | "repo" | "scratch")) => m,
            _ if self.worktree.is_some() => "worktree",
            _ if !self.workspace.is_empty() => "repo",
            _ => "scratch",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attention {
    pub id: String,
    pub bot_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    pub text: String,
    /// low / normal / high
    pub urgency: String,
    pub at: i64,
}

/// A message on its way out through a connector (a reply into a conversation, or a notification). The key is the
/// idempotency key the connector gets, so retries never send twice
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxRow {
    pub key: String,
    pub instance_id: String,
    /// reply / notify
    pub kind: String,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub thread: String,
    #[serde(default)]
    pub reply_to: Option<String>,
    pub text: String,
    /// pending / sent / gone / failed
    pub state: String,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub error: Option<String>,
    pub next_at: i64,
    pub created_at: i64,
}

/// One run of a routine. Only the latest `RUNS_KEPT` per routine are kept
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRun {
    pub id: String,
    pub bot_id: String,
    pub routine_id: String,
    pub name: String,
    /// queued / running / done / nothing / failed / skipped
    pub state: String,
    /// Started by "Run now" rather than the schedule
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub summary: String,
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
}

pub const RUNS_KEPT: usize = 20;

/// An outgoing action the Bot drafted that waits for the owner
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRow {
    pub id: String,
    pub bot_id: String,
    /// reply / tool
    pub kind: String,
    /// pending / approved / rejected / expired
    pub state: ApprovalState,
    pub instance_id: String,
    /// reply: the event answered, its conversation and message
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub thread: String,
    #[serde(default)]
    pub reply_to: Option<String>,
    /// reply: the text to send; tool: what the call does, in the Bot's words
    #[serde(default)]
    pub text: String,
    /// Original drafted text before the owner edited it (set only when edited on approval)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_text: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub input: Value,
    /// For the card: the connector instance's name, and the message a reply answers (who, what)
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub quote_from: String,
    #[serde(default)]
    pub quote: String,
    /// What carrying it out gave (sent, the tool's answer, an error)
    #[serde(default)]
    pub result: Option<String>,
    pub created_at: i64,
    #[serde(default)]
    pub decided_at: Option<i64>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS bots (
                 id TEXT PRIMARY KEY, config TEXT NOT NULL, notes TEXT NOT NULL DEFAULT '',
                 session TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS bot_prompts (
                 bot_id TEXT NOT NULL, revision INTEGER NOT NULL, base_revision INTEGER NOT NULL,
                 sections TEXT NOT NULL, origin TEXT NOT NULL, at INTEGER NOT NULL,
                 PRIMARY KEY (bot_id, revision));
             CREATE TABLE IF NOT EXISTS plugin_instances (
                 id TEXT PRIMARY KEY, plugin_id TEXT NOT NULL, name TEXT NOT NULL, config TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS plugin_kv (
                 instance_id TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                 PRIMARY KEY (instance_id, key));
             CREATE TABLE IF NOT EXISTS trigger_events (
                 id TEXT PRIMARY KEY, instance_id TEXT NOT NULL, bot_id TEXT NOT NULL, key TEXT NOT NULL,
                 at INTEGER NOT NULL, disposition TEXT NOT NULL, task_id TEXT, data TEXT NOT NULL,
                 UNIQUE (instance_id, bot_id, key));
             CREATE INDEX IF NOT EXISTS trigger_events_bot ON trigger_events (bot_id, at);
             CREATE TABLE IF NOT EXISTS tasks (
                 id TEXT PRIMARY KEY, bot_id TEXT NOT NULL, state TEXT NOT NULL, created_at INTEGER NOT NULL,
                 data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS tasks_bot ON tasks (bot_id, created_at);
             CREATE TABLE IF NOT EXISTS attention (
                 id TEXT PRIMARY KEY, bot_id TEXT NOT NULL, task_id TEXT, text TEXT NOT NULL,
                 urgency TEXT NOT NULL, at INTEGER NOT NULL, resolved_at INTEGER);
             CREATE TABLE IF NOT EXISTS outbox (
                 key TEXT PRIMARY KEY, instance_id TEXT NOT NULL, state TEXT NOT NULL, next_at INTEGER NOT NULL,
                 created_at INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS outbox_due ON outbox (state, next_at);
             CREATE TABLE IF NOT EXISTS routine_runs (
                 id TEXT PRIMARY KEY, bot_id TEXT NOT NULL, routine_id TEXT NOT NULL, state TEXT NOT NULL,
                 started_at INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS routine_runs_bot ON routine_runs (bot_id, routine_id, started_at);
             CREATE TABLE IF NOT EXISTS approvals (
                 id TEXT PRIMARY KEY, bot_id TEXT NOT NULL, state TEXT NOT NULL, created_at INTEGER NOT NULL,
                 data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS approvals_state ON approvals (state, created_at);
             CREATE TABLE IF NOT EXISTS bot_memories (
                 id TEXT PRIMARY KEY, bot_id TEXT NOT NULL, scope TEXT NOT NULL DEFAULT '',
                 content TEXT NOT NULL, source TEXT NOT NULL DEFAULT 'bot', updated_at INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS bot_memories_bot ON bot_memories (bot_id, scope);
             CREATE TABLE IF NOT EXISTS bot_inbox (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, bot_id TEXT NOT NULL, created_at INTEGER NOT NULL,
                 data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS bot_inbox_bot ON bot_inbox (bot_id, id);",
        )?;
        Ok(Store { db: Mutex::new(db) })
    }

    // ---------- bots ----------

    pub fn bots(&self) -> Result<Vec<BotRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT config, notes, session, created_at, updated_at FROM bots ORDER BY created_at")?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get(3)?, r.get(4)?))
        })?;
        let mut out = vec![];
        for row in rows {
            let (config, notes, session, created_at, updated_at) = row?;
            let Ok(config) = serde_json::from_str(&config) else { continue };
            out.push(BotRow {
                config,
                notes,
                session: session.and_then(|s| serde_json::from_str(&s).ok()),
                created_at,
                updated_at,
            });
        }
        Ok(out)
    }

    pub fn bot(&self, id: &str) -> Result<BotRow> {
        self.bots()?.into_iter().find(|b| b.config.id == id).ok_or_else(|| {
            anyhow::Error::from(
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.notFound",
                    format!("Bot not found: {id}"),
                )
                .param("id", id),
            )
        })
    }

    pub fn save_bot(&self, c: &BotConfig, now: i64) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO bots (id, config, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(id) DO UPDATE SET config = excluded.config, updated_at = excluded.updated_at",
            params![c.id, serde_json::to_string(c)?, now],
        )?;
        Ok(())
    }

    /// Atomically read the latest Bot config + SOP history, assign non-reused SOP ids & monotonic versions,
    /// record prompt revisions when prompt/SOPs changed, and persist `bots` + `sop_history` in one SQLite tx.
    pub fn save_bot_tx(
        &self,
        mut c: BotConfig,
        origin: &str,
        now: i64,
        new_id: impl FnOnce() -> String,
    ) -> Result<SavedBotTx> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;

        c.id = c.id.trim().to_string();
        let old = if c.id.is_empty() {
            c.id = new_id();
            None
        } else {
            let row: Option<(String, String, Option<String>, i64, i64)> = tx
                .query_row(
                    "SELECT config, notes, session, created_at, updated_at FROM bots WHERE id = ?1",
                    params![&c.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let Some((raw_cfg, notes, session, created_at, updated_at)) = row else {
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.notFound",
                    format!("Bot not found: {}", c.id),
                )
                .param("id", c.id.as_str())
                .into());
            };
            let config: BotConfig = serde_json::from_str(&raw_cfg)?;
            Some(BotRow {
                config,
                notes,
                session: session.and_then(|s| serde_json::from_str(&s).ok()),
                created_at,
                updated_at,
            })
        };

        let kv_ns = format!("bot:{}", c.id);
        let raw_hist: Option<String> = tx
            .query_row(
                "SELECT value FROM plugin_kv WHERE instance_id = ?1 AND key = 'sop_history'",
                params![&kv_ns],
                |r| r.get(0),
            )
            .optional()?;
        let mut history: SopHistory = raw_hist
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        // Backfill legacy Bots/prompts/tasks created before `sop_history` tracking existed
        if raw_hist.is_none() {
            if let Some(o) = &old {
                for s in &o.config.sops {
                    history.record_sop_id(&s.id, s.version);
                }
            }
            {
                let mut st = tx.prepare("SELECT sections FROM bot_prompts WHERE bot_id = ?1")?;
                let rows = st.query_map(params![&c.id], |r| r.get::<_, String>(0))?;
                for raw in rows {
                    if let Ok(snap) = serde_json::from_str::<PromptSnapshot>(&raw?) {
                        for s in &snap.sops {
                            history.record_sop_id(&s.id, s.version);
                        }
                    }
                }
            }
            {
                let mut st = tx.prepare("SELECT data FROM tasks WHERE bot_id = ?1")?;
                let rows = st.query_map(params![&c.id], |r| r.get::<_, String>(0))?;
                for raw in rows {
                    if let Ok(t) = serde_json::from_str::<TaskRow>(&raw?) {
                        if let Some(sid) = t.spec["sop"].as_str() {
                            let ver = t.spec["sopVersion"]
                                .as_u64()
                                .max(t.spec["sopNotifiedVersion"].as_u64())
                                .unwrap_or(1) as u32;
                            history.record_sop_id(sid, ver);
                        }
                    }
                }
            }
        }

        c.normalize_with_sop_history(&mut history);
        c.validate()?;
        let old_sops: &[Sop] = old.as_ref().map(|o| o.config.sops.as_slice()).unwrap_or(&[]);
        c.bump_sop_versions_with_history(old_sops, &mut history);

        let prompt_changed = old.as_ref().map_or(true, |o| o.config.prompt != c.prompt || o.config.sops != c.sops);
        if prompt_changed {
            let base = old.as_ref().map(|o| o.config.prompt_revision).unwrap_or(0);
            let last: u32 = tx.query_row(
                "SELECT COALESCE(MAX(revision), 0) FROM bot_prompts WHERE bot_id = ?1",
                params![&c.id],
                |r| r.get(0),
            )?;
            let snap = PromptSnapshot { sections: c.prompt.clone(), sops: c.sops.clone() };
            tx.execute(
                "INSERT INTO bot_prompts (bot_id, revision, base_revision, sections, origin, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![&c.id, last + 1, base, serde_json::to_string(&snap)?, origin, now],
            )?;
            c.prompt_revision = last + 1;
        } else if let Some(o) = &old {
            c.prompt_revision = o.config.prompt_revision;
        }

        tx.execute(
            "INSERT INTO bots (id, config, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(id) DO UPDATE SET config = excluded.config, updated_at = excluded.updated_at",
            params![&c.id, serde_json::to_string(&c)?, now],
        )?;
        tx.execute(
            "INSERT INTO plugin_kv (instance_id, key, value) VALUES (?1, 'sop_history', ?2)
             ON CONFLICT(instance_id, key) DO UPDATE SET value = excluded.value",
            params![&kv_ns, serde_json::to_string(&history)?],
        )?;
        tx.commit()?;
        Ok(SavedBotTx { config: c, old })
    }

    pub fn set_bot_session(&self, id: &str, s: Option<&SessionRef>) -> Result<()> {
        let v = s.map(serde_json::to_string).transpose()?;
        self.db.lock().unwrap().execute("UPDATE bots SET session = ?2 WHERE id = ?1", params![id, v])?;
        Ok(())
    }

    pub fn set_notes(&self, id: &str, notes: &str) -> Result<()> {
        self.db.lock().unwrap().execute("UPDATE bots SET notes = ?2 WHERE id = ?1", params![id, notes])?;
        Ok(())
    }

    pub fn delete_bot(&self, id: &str) -> Result<()> {
        let db = self.db.lock().unwrap();
        for sql in [
            "DELETE FROM bots WHERE id = ?1",
            "DELETE FROM bot_prompts WHERE bot_id = ?1",
            "DELETE FROM bot_memories WHERE bot_id = ?1",
            "DELETE FROM trigger_events WHERE bot_id = ?1",
            "DELETE FROM tasks WHERE bot_id = ?1",
            "DELETE FROM attention WHERE bot_id = ?1",
            "DELETE FROM routine_runs WHERE bot_id = ?1",
            "DELETE FROM approvals WHERE bot_id = ?1",
            "DELETE FROM outbox WHERE state = 'pending' AND json_extract(data, '$.botId') = ?1",
            "DELETE FROM bot_inbox WHERE bot_id = ?1",
            // The engine's own counters (tokens) live next to plugin kv
            "DELETE FROM plugin_kv WHERE instance_id = 'bot:' || ?1",
        ] {
            db.execute(sql, params![id])?;
        }
        Ok(())
    }

    // ---------- prompts ----------

    /// Store a new prompt (and SOP) revision; returns its number
    pub fn add_prompt(&self, bot_id: &str, base: u32, sections: &PromptSections, sops: &[Sop], origin: &str, now: i64) -> Result<u32> {
        let db = self.db.lock().unwrap();
        let last: u32 = db
            .query_row("SELECT COALESCE(MAX(revision), 0) FROM bot_prompts WHERE bot_id = ?1", params![bot_id], |r| r.get(0))?;
        let snap = PromptSnapshot { sections: sections.clone(), sops: sops.to_vec() };
        db.execute(
            "INSERT INTO bot_prompts (bot_id, revision, base_revision, sections, origin, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![bot_id, last + 1, base, serde_json::to_string(&snap)?, origin, now],
        )?;
        Ok(last + 1)
    }

    pub fn prompts(&self, bot_id: &str) -> Result<Vec<PromptRevision>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT revision, base_revision, sections, origin, at FROM bot_prompts WHERE bot_id = ?1 ORDER BY revision DESC",
        )?;
        let rows = st.query_map(params![bot_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?, r.get(4)?))
        })?;
        let mut out = vec![];
        for row in rows {
            let (revision, base_revision, raw, origin, at) = row?;
            let snap: PromptSnapshot = serde_json::from_str(&raw).unwrap_or_default();
            out.push(PromptRevision {
                revision,
                base_revision,
                sections: snap.sections,
                sops: snap.sops,
                origin,
                at,
            });
        }
        Ok(out)
    }

    // ---------- plugin instances ----------

    pub fn instances(&self) -> Result<Vec<Instance>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT id, plugin_id, name, config, enabled FROM plugin_instances ORDER BY created_at")?;
        let rows = st.query_map([], |r| {
            Ok(Instance {
                id: r.get(0)?,
                connector_id: r.get(1)?,
                name: r.get(2)?,
                config: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null),
                enabled: r.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn save_instance(&self, i: &Instance, now: i64) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO plugin_instances (id, plugin_id, name, config, enabled, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, config = excluded.config, enabled = excluded.enabled",
            params![i.id, i.connector_id, i.name, serde_json::to_string(&i.config)?, i.enabled as i64, now],
        )?;
        Ok(())
    }

    pub fn delete_instance(&self, id: &str) -> Result<()> {
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM plugin_instances WHERE id = ?1", params![id])?;
        db.execute("DELETE FROM plugin_kv WHERE instance_id = ?1", params![id])?;
        Ok(())
    }

    pub fn kv_get(&self, instance: &str, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM plugin_kv WHERE instance_id = ?1 AND key = ?2",
                params![instance, key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn kv_set(&self, instance: &str, key: &str, value: Option<&str>) -> Result<()> {
        let db = self.db.lock().unwrap();
        match value {
            Some(v) => db.execute(
                "INSERT INTO plugin_kv (instance_id, key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT(instance_id, key) DO UPDATE SET value = excluded.value",
                params![instance, key, v],
            )?,
            None => db.execute("DELETE FROM plugin_kv WHERE instance_id = ?1 AND key = ?2", params![instance, key])?,
        };
        Ok(())
    }

    // ---------- events ----------

    /// Insert an event for a Bot; false if that Bot already has an event with the same source key
    pub fn add_event(&self, e: &EventRow) -> Result<bool> {
        let n = self.db.lock().unwrap().execute(
            "INSERT OR IGNORE INTO trigger_events (id, instance_id, bot_id, key, at, disposition, task_id, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![e.id, e.instance_id, e.bot_id, e.key, e.at, e.disposition.as_str(), e.task_id, serde_json::to_string(e)?],
        )?;
        Ok(n > 0)
    }

    pub fn update_event(&self, e: &EventRow) -> Result<()> {
        put_event(&self.db.lock().unwrap(), e)
    }

    pub fn event(&self, id: &str) -> Result<EventRow> {
        let data: String = self
            .db
            .lock()
            .unwrap()
            .query_row("SELECT data FROM trigger_events WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.eventNotFound",
                    format!("Event not found: {id}"),
                )
                .param("id", id)
            })?;
        Ok(serde_json::from_str(&data)?)
    }

    /// Newest first; `before` pages back by time, `disposition` keeps only that kind
    pub fn events(&self, bot_id: &str, before: Option<i64>, limit: usize, disposition: Option<EventDisposition>) -> Result<Vec<EventRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT data FROM trigger_events WHERE bot_id = ?1 AND at < ?2 AND (?4 IS NULL OR disposition = ?4)
             ORDER BY at DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![bot_id, before.unwrap_or(i64::MAX), limit as i64, disposition.map(EventDisposition::as_str)], |r| {
            r.get::<_, String>(0)
        })?;
        let mut out = vec![];
        for r in rows {
            if let Ok(e) = serde_json::from_str(&r?) {
                out.push(e);
            }
        }
        Ok(out)
    }

    // ---------- tasks ----------

    pub fn save_task(&self, t: &TaskRow) -> Result<()> {
        put_task(&self.db.lock().unwrap(), t)
    }

    /// Atomically load, mutate, and persist a `TaskRow` inside a single SQLite transaction.
    /// Returning `Ok(None)` skips writing and leaves the row untouched.
    pub fn update_task<R>(&self, id: &str, f: impl FnOnce(&mut TaskRow) -> Result<Option<R>>) -> Result<Option<R>> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let data: String = tx
            .query_row("SELECT data FROM tasks WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.taskNotFound",
                    format!("Task not found: {id}"),
                )
                .param("id", id)
            })?;
        let mut t: TaskRow = serde_json::from_str(&data)?;
        let out = f(&mut t)?;
        if out.is_some() {
            put_task(&tx, &t)?;
            tx.commit()?;
        }
        Ok(out)
    }

    /// Atomically mark an event as attached and append its thread/id onto the target `TaskRow` in one transaction.
    pub fn attach_event_to_task(&self, event: &EventRow, task_id: &str) -> Result<TaskRow> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let data: String = tx
            .query_row("SELECT data FROM tasks WHERE id = ?1", params![task_id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.taskNotFound",
                    format!("Task not found: {task_id}"),
                )
                .param("id", task_id)
            })?;
        let mut t: TaskRow = serde_json::from_str(&data)?;
        if t.bot_id != event.bot_id {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "bots.taskNotFound",
                format!("Task not found: {task_id}"),
            )
            .param("id", task_id)
            .into());
        }
        put_event(&tx, event)?;
        if !t.threads.contains(&event.thread) {
            t.threads.push(event.thread.clone());
        }
        if !t.event_ids.contains(&event.id) {
            t.event_ids.push(event.id.clone());
        }
        put_task(&tx, &t)?;
        tx.commit()?;
        Ok(t)
    }

    /// A new task, the events it takes and its acknowledgement in one transaction: a crash can't leave a task whose
    /// events still look unhandled, or one the requester is never told about
    pub fn spawn(&self, t: &TaskRow, events: &[EventRow], ack: Option<&OutboxRow>) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        put_task(&tx, t)?;
        for e in events {
            put_event(&tx, e)?;
        }
        if let Some(o) = ack {
            put_outbox(&tx, o)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn task(&self, id: &str) -> Result<TaskRow> {
        let data: String = self
            .db
            .lock()
            .unwrap()
            .query_row("SELECT data FROM tasks WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.taskNotFound",
                    format!("Task not found: {id}"),
                )
                .param("id", id)
            })?;
        Ok(serde_json::from_str(&data)?)
    }

    /// A Bot's tasks (all Bots when None), newest first
    pub fn tasks(&self, bot_id: Option<&str>, limit: usize) -> Result<Vec<TaskRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT data FROM tasks WHERE (?1 IS NULL OR bot_id = ?1) ORDER BY created_at DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![bot_id, limit as i64], |r| r.get::<_, String>(0))?;
        let mut out = vec![];
        for r in rows {
            if let Ok(t) = serde_json::from_str(&r?) {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// Every task of one Bot without a row cap (used when deleting a Bot)
    pub fn bot_tasks(&self, bot_id: &str) -> Result<Vec<TaskRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT data FROM tasks WHERE bot_id = ?1 ORDER BY created_at DESC")?;
        let rows = st.query_map(params![bot_id], |r| r.get::<_, String>(0))?;
        let mut out = vec![];
        for r in rows {
            if let Ok(t) = serde_json::from_str(&r?) {
                out.push(t);
            }
        }
        Ok(out)
    }

    pub fn active_tasks(&self) -> Result<Vec<TaskRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT data FROM tasks WHERE state IN ('queued', 'working', 'needsYou', 'reviewing') ORDER BY created_at",
        )?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = vec![];
        for r in rows {
            if let Ok(t) = serde_json::from_str(&r?) {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// Ended tasks not cleaned up yet
    pub fn untidy_tasks(&self) -> Result<Vec<TaskRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT data FROM tasks WHERE state IN ('done', 'failed', 'stopped') AND json_extract(data, '$.cleanedAt') IS NULL",
        )?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = vec![];
        for r in rows {
            if let Ok(t) = serde_json::from_str(&r?) {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// (time, disposition) of the events and (time, state) of the tasks since `since`, for statistics
    pub fn activity_since(&self, bot_id: &str, since: i64) -> Result<(Vec<(i64, String)>, Vec<(i64, String)>)> {
        let db = self.db.lock().unwrap();
        let pairs = |sql: &str| -> Result<Vec<(i64, String)>> {
            let mut st = db.prepare(sql)?;
            let rows = st.query_map(params![bot_id, since], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        let events = pairs("SELECT at, disposition FROM trigger_events WHERE bot_id = ?1 AND at >= ?2")?;
        let tasks = pairs("SELECT created_at, state FROM tasks WHERE bot_id = ?1 AND created_at >= ?2")?;
        Ok((events, tasks))
    }

    pub fn tasks_since(&self, bot_id: &str, since: i64) -> Result<u32> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM tasks WHERE bot_id = ?1 AND created_at >= ?2",
            params![bot_id, since],
            |r| r.get(0),
        )?)
    }

    // ---------- outbox ----------

    /// false: the key is already there (the earlier attempt stands)
    pub fn outbox_add(&self, o: &OutboxRow) -> Result<bool> {
        put_outbox(&self.db.lock().unwrap(), o)
    }

    pub fn outbox_save(&self, o: &OutboxRow) -> Result<()> {
        self.db.lock().unwrap().execute(
            "UPDATE outbox SET state = ?2, next_at = ?3, data = ?4 WHERE key = ?1",
            params![o.key, o.state, o.next_at, serde_json::to_string(o)?],
        )?;
        Ok(())
    }

    pub fn outbox_get(&self, key: &str) -> Result<OutboxRow> {
        let data: String = self.db.lock().unwrap().query_row("SELECT data FROM outbox WHERE key = ?1", params![key], |r| r.get(0))?;
        Ok(serde_json::from_str(&data)?)
    }

    /// Pending messages due for an attempt
    pub fn outbox_due(&self, now: i64) -> Result<Vec<OutboxRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT data FROM outbox WHERE state = 'pending' AND next_at <= ?1 ORDER BY created_at LIMIT 50")?;
        let rows = st.query_map(params![now], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).filter_map(|d| serde_json::from_str(&d).ok()).collect())
    }

    /// Newest first, for the plugins page and Bot details outbox panel
    pub fn outbox(&self, instance_id: Option<&str>, bot_id: Option<&str>, limit: usize) -> Result<Vec<OutboxRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT data FROM outbox
             WHERE (?1 IS NULL OR instance_id = ?1)
               AND (?2 IS NULL OR json_extract(data, '$.botId') = ?2)
             ORDER BY created_at DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![instance_id, bot_id, limit as i64], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).filter_map(|d| serde_json::from_str(&d).ok()).collect())
    }

    /// Forget everything about an instance (uninstalling without keeping data)
    pub fn purge_instance(&self, id: &str) -> Result<()> {
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM plugin_kv WHERE instance_id = ?1", params![id])?;
        db.execute("DELETE FROM outbox WHERE instance_id = ?1", params![id])?;
        db.execute("DELETE FROM plugin_instances WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ---------- attention ----------

    pub fn add_attention(&self, a: &Attention) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO attention (id, bot_id, task_id, text, urgency, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![a.id, a.bot_id, a.task_id, a.text, a.urgency, a.at],
        )?;
        Ok(())
    }

    pub fn attention(&self, bot_id: Option<&str>) -> Result<Vec<Attention>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT id, bot_id, task_id, text, urgency, at FROM attention
             WHERE resolved_at IS NULL AND (?1 IS NULL OR bot_id = ?1) ORDER BY at DESC",
        )?;
        let rows = st.query_map(params![bot_id], |r| {
            Ok(Attention {
                id: r.get(0)?,
                bot_id: r.get(1)?,
                task_id: r.get(2)?,
                text: r.get(3)?,
                urgency: r.get(4)?,
                at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Resolve one item, or everything about a task
    pub fn resolve_attention(&self, id: Option<&str>, task_id: Option<&str>, now: i64) -> Result<()> {
        let db = self.db.lock().unwrap();
        if let Some(id) = id {
            db.execute("UPDATE attention SET resolved_at = ?2 WHERE id = ?1", params![id, now])?;
        }
        if let Some(t) = task_id {
            db.execute("UPDATE attention SET resolved_at = ?2 WHERE task_id = ?1 AND resolved_at IS NULL", params![t, now])?;
        }
        Ok(())
    }

    /// Resolve everything open for a Bot
    pub fn resolve_bot_attention(&self, bot_id: &str, now: i64) -> Result<()> {
        let db = self.db.lock().unwrap();
        db.execute("UPDATE attention SET resolved_at = ?2 WHERE bot_id = ?1 AND resolved_at IS NULL", params![bot_id, now])?;
        Ok(())
    }

    // ---------- routine runs ----------

    /// Insert or update a run; a new one drops the routine's runs past `RUNS_KEPT`
    pub fn save_run(&self, r: &RoutineRun) -> Result<()> {
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT OR REPLACE INTO routine_runs (id, bot_id, routine_id, state, started_at, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![r.id, r.bot_id, r.routine_id, r.state, r.started_at, serde_json::to_string(r)?],
        )?;
        db.execute(
            "DELETE FROM routine_runs WHERE bot_id = ?1 AND routine_id = ?2 AND id NOT IN
             (SELECT id FROM routine_runs WHERE bot_id = ?1 AND routine_id = ?2 ORDER BY started_at DESC LIMIT ?3)",
            params![r.bot_id, r.routine_id, RUNS_KEPT as i64],
        )?;
        Ok(())
    }

    pub fn run(&self, id: &str) -> Result<RoutineRun> {
        let db = self.db.lock().unwrap();
        let data: String = db
            .query_row("SELECT data FROM routine_runs WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.routineRunNotFound",
                    "Routine run not found",
                )
            })?;
        Ok(serde_json::from_str(&data)?)
    }

    /// Runs of a Bot, newest first; one routine's when `routine_id` is given
    pub fn runs(&self, bot_id: &str, routine_id: Option<&str>, limit: usize) -> Result<Vec<RoutineRun>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT data FROM routine_runs WHERE bot_id = ?1 AND (?2 IS NULL OR routine_id = ?2) ORDER BY started_at DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![bot_id, routine_id, limit as i64], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok().and_then(|d| serde_json::from_str(&d).ok())).collect())
    }

    /// Runs that haven't ended (queued or running)
    pub fn open_runs(&self) -> Result<Vec<RoutineRun>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT data FROM routine_runs WHERE state IN ('queued', 'running')")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok().and_then(|d| serde_json::from_str(&d).ok())).collect())
    }

    // ---------- approvals ----------

    pub fn save_approval(&self, a: &ApprovalRow) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT OR REPLACE INTO approvals (id, bot_id, state, created_at, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![a.id, a.bot_id, a.state.as_str(), a.created_at, serde_json::to_string(a)?],
        )?;
        Ok(())
    }

    pub fn approval(&self, id: &str) -> Result<ApprovalRow> {
        let db = self.db.lock().unwrap();
        let data: String = db
            .query_row("SELECT data FROM approvals WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.approvalNotFound",
                    "Pending approval not found",
                )
            })?;
        Ok(serde_json::from_str(&data)?)
    }

    /// Newest first; filtered by Bot and state when given
    pub fn approvals(&self, bot_id: Option<&str>, state: Option<ApprovalState>, limit: usize) -> Result<Vec<ApprovalRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT data FROM approvals WHERE (?1 IS NULL OR bot_id = ?1) AND (?2 IS NULL OR state = ?2)
             ORDER BY created_at DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![bot_id, state.map(ApprovalState::as_str), limit as i64], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok().and_then(|d| serde_json::from_str(&d).ok())).collect())
    }

    // ---------- memories ----------

    /// All memories of a Bot (optionally filtered to one exact scope: "" for global or "<host>:<cwd>"), newest first
    pub fn memories(&self, bot_id: &str, scope: Option<&str>) -> Result<Vec<MemoryRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories
             WHERE bot_id = ?1 AND (?2 IS NULL OR scope = ?2)
             ORDER BY updated_at DESC, id ASC",
        )?;
        let rows = st.query_map(params![bot_id, scope], |r| {
            Ok(MemoryRow {
                id: r.get(0)?,
                bot_id: r.get(1)?,
                scope: r.get(2)?,
                content: r.get(3)?,
                source: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn memory(&self, id: &str) -> Result<MemoryRow> {
        self.db
            .lock()
            .unwrap()
            .query_row(
                "SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories WHERE id = ?1",
                params![id],
                |r| {
                    Ok(MemoryRow {
                        id: r.get(0)?,
                        bot_id: r.get(1)?,
                        scope: r.get(2)?,
                        content: r.get(3)?,
                        source: r.get(4)?,
                        updated_at: r.get(5)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| {
                anyhow::Error::from(
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "bots.memoryNotFound",
                        format!("Memory not found: {id}"),
                    )
                    .param("id", id),
                )
            })
    }

    /// Global memories (`scope == ""`) plus memories matching this task's exact canonical workspace (`"<host>:<cwd>"`),
    /// global first then workspace, newest first within each group
    pub fn memories_for_task(&self, bot_id: &str, host: &str, workspace_cwd: &str) -> Result<Vec<MemoryRow>> {
        let ws_key = BotConfig::workspace_key(host, workspace_cwd);
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(
            "SELECT id, bot_id, scope, content, source, updated_at FROM bot_memories
             WHERE bot_id = ?1 AND (scope = '' OR (?2 != '' AND scope = ?2))
             ORDER BY CASE WHEN scope = '' THEN 0 ELSE 1 END, updated_at DESC, id ASC",
        )?;
        let rows = st.query_map(params![bot_id, ws_key], |r| {
            Ok(MemoryRow {
                id: r.get(0)?,
                bot_id: r.get(1)?,
                scope: r.get(2)?,
                content: r.get(3)?,
                source: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Insert or update a Bot memory with exact-content deduplication and strict capacity guards (no silent eviction)
    pub fn save_memory(&self, bot_id: &str, id: Option<&str>, scope: &str, content: &str, source: &str, now: i64) -> Result<MemoryRow> {
        let content = content.trim();
        if content.is_empty() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.memoryEmpty",
                "Memory content cannot be empty",
            )
            .into());
        }
        let content: String = if content.chars().count() > MEMORY_MAX_CHARS {
            let mut s: String = content.chars().take(MEMORY_MAX_CHARS).collect();
            s.push('…');
            s
        } else {
            content.to_string()
        };
        let scope = scope.trim().to_string();
        let db = self.db.lock().unwrap();

        if let Some(id) = id.map(str::trim).filter(|s| !s.is_empty()) {
            let existing: Option<(String, String)> = db
                .query_row("SELECT bot_id, scope FROM bot_memories WHERE id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let Some((owner_bot, old_scope)) = existing else {
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.memoryNotFound",
                    format!("Memory not found: {id}"),
                )
                .param("id", id)
                .into());
            };
            if owner_bot != bot_id {
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.memoryNotFound",
                    format!("Memory not found: {id}"),
                )
                .param("id", id)
                .into());
            }
            if old_scope != scope {
                let scope_count: i64 = db.query_row(
                    "SELECT COUNT(*) FROM bot_memories WHERE bot_id = ?1 AND scope = ?2",
                    params![bot_id, scope],
                    |r| r.get(0),
                )?;
                if scope_count as usize >= MEMORY_MAX_SCOPE {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "bots.memoryScopeLimitReached",
                        format!("Memory limit for this scope reached ({MEMORY_MAX_SCOPE}); call memory_list and memory_delete to merge or clean up old memories first"),
                    )
                    .param("limit", MEMORY_MAX_SCOPE)
                    .into());
                }
            }
            db.execute(
                "UPDATE bot_memories SET scope = ?2, content = ?3, source = ?4, updated_at = ?5 WHERE id = ?1",
                params![id, scope, content, source, now],
            )?;
            return Ok(MemoryRow { id: id.to_string(), bot_id: bot_id.to_string(), scope, content, source: source.to_string(), updated_at: now });
        }

        // Exact deduplication within the same scope: keep the existing id and bump updated_at
        let dup: Option<(String, String)> = db
            .query_row(
                "SELECT id, source FROM bot_memories WHERE bot_id = ?1 AND scope = ?2 AND content = ?3 LIMIT 1",
                params![bot_id, scope, content],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((dup_id, old_source)) = dup {
            // Preserve higher-trust source label (owner > review > task > bot)
            let rank = |s: &str| match s {
                "owner" => 3,
                "review" => 2,
                "task" => 1,
                _ => 0,
            };
            let kept_source = if rank(source) >= rank(&old_source) { source.to_string() } else { old_source };
            db.execute(
                "UPDATE bot_memories SET source = ?2, updated_at = ?3 WHERE id = ?1",
                params![dup_id, kept_source, now],
            )?;
            return Ok(MemoryRow { id: dup_id, bot_id: bot_id.to_string(), scope, content, source: kept_source, updated_at: now });
        }

        let total: i64 = db.query_row("SELECT COUNT(*) FROM bot_memories WHERE bot_id = ?1", params![bot_id], |r| r.get(0))?;
        if total as usize >= MEMORY_MAX_TOTAL {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.memoryTotalLimitReached",
                format!("Memory store limit reached ({MEMORY_MAX_TOTAL}); call memory_list and memory_delete to merge or clean up outdated memories first"),
            )
            .param("limit", MEMORY_MAX_TOTAL)
            .into());
        }
        let scope_count: i64 = db.query_row(
            "SELECT COUNT(*) FROM bot_memories WHERE bot_id = ?1 AND scope = ?2",
            params![bot_id, scope],
            |r| r.get(0),
        )?;
        if scope_count as usize >= MEMORY_MAX_SCOPE {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.memoryScopeLimitReached",
                format!("Memory limit for this scope reached ({MEMORY_MAX_SCOPE}); call memory_list and memory_delete to merge or clean up old memories first"),
            )
            .param("limit", MEMORY_MAX_SCOPE)
            .into());
        }

        let new_id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        db.execute(
            "INSERT INTO bot_memories (id, bot_id, scope, content, source, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![new_id, bot_id, scope, content, source, now],
        )?;
        Ok(MemoryRow { id: new_id, bot_id: bot_id.to_string(), scope, content, source: source.to_string(), updated_at: now })
    }

    pub fn delete_memory(&self, bot_id: &str, id: &str) -> Result<bool> {
        let n = self
            .db
            .lock()
            .unwrap()
            .execute("DELETE FROM bot_memories WHERE id = ?1 AND bot_id = ?2", params![id, bot_id])?;
        Ok(n > 0)
    }

    // ---------- approvals atomic claim ----------

    /// Atomically claim a pending approval row (`next_state` is `Approved`, `Rejected`, or `Expired`).
    /// Returns `Ok(None)` when already handled; otherwise returns `(updated_row, edited_reply, original_text)`.
    pub fn claim_approval(
        &self,
        id: &str,
        next_state: ApprovalState,
        decided_at: i64,
        edited_reply_text: Option<&str>,
    ) -> Result<Option<(ApprovalRow, bool, String)>> {
        if next_state == ApprovalState::Pending {
            bail!("Invalid approval transition back to pending");
        }
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let data: String = tx
            .query_row("SELECT data FROM approvals WHERE id = ?1", params![id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.approvalNotFound",
                    "Pending approval not found",
                )
            })?;
        let mut ap: ApprovalRow = serde_json::from_str(&data)?;
        if ap.state != ApprovalState::Pending {
            return Ok(None);
        }
        let original = ap.text.clone();
        let mut edited = false;
        if next_state == ApprovalState::Approved && ap.kind == "reply" {
            if let Some(t) = edited_reply_text.map(str::trim).filter(|t| !t.is_empty() && *t != ap.text.trim()) {
                ap.original_text = Some(original.clone());
                ap.text = t.to_string();
                edited = true;
            }
        }
        ap.state = next_state;
        ap.decided_at = Some(decided_at);
        let n = tx.execute(
            "UPDATE approvals SET state = ?2, data = ?3 WHERE id = ?1 AND state = 'pending'",
            params![id, ap.state.as_str(), serde_json::to_string(&ap)?],
        )?;
        tx.commit()?;
        Ok((n == 1).then_some((ap, edited, original)))
    }

    pub fn expire_approval(&self, id: &str, now: i64) -> Result<Option<ApprovalRow>> {
        Ok(self.claim_approval(id, ApprovalState::Expired, now, None)?.map(|(ap, _, _)| ap))
    }

    // ---------- persisted bot inbox ----------

    pub fn add_inbox(&self, bot_id: &str, now: i64, data: &str) -> Result<i64> {
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO bot_inbox (bot_id, created_at, data) VALUES (?1, ?2, ?3)",
            params![bot_id, now, data],
        )?;
        Ok(db.last_insert_rowid())
    }

    /// Insert a trigger event and optionally enqueue its Bot inbox item in one transaction.
    pub fn add_event_with_inbox(&self, e: &EventRow, inbox_data: Option<&str>, now: i64) -> Result<(bool, Option<i64>)> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO trigger_events (id, instance_id, bot_id, key, at, disposition, task_id, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![e.id, e.instance_id, e.bot_id, e.key, e.at, e.disposition.as_str(), e.task_id, serde_json::to_string(e)?],
        )?;
        if n == 0 {
            tx.commit()?;
            return Ok((false, None));
        }
        let inbox_id = if let Some(data) = inbox_data {
            tx.execute(
                "INSERT INTO bot_inbox (bot_id, created_at, data) VALUES (?1, ?2, ?3)",
                params![e.bot_id, now, data],
            )?;
            Some(tx.last_insert_rowid())
        } else {
            None
        };
        tx.commit()?;
        Ok((true, inbox_id))
    }

    pub fn update_event_with_inbox(&self, e: &EventRow, inbox_data: &str, now: i64) -> Result<i64> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        put_event(&tx, e)?;
        tx.execute(
            "INSERT INTO bot_inbox (bot_id, created_at, data) VALUES (?1, ?2, ?3)",
            params![e.bot_id, now, inbox_data],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    pub fn load_inbox(&self) -> Result<Vec<(i64, String, String)>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT id, bot_id, data FROM bot_inbox ORDER BY id ASC")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_inbox(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        for &id in ids {
            if id > 0 {
                tx.execute("DELETE FROM bot_inbox WHERE id = ?1", params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

fn put_task(db: &Connection, t: &TaskRow) -> Result<()> {
    db.execute(
        "INSERT INTO tasks (id, bot_id, state, created_at, data) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET state = excluded.state, data = excluded.data",
        params![t.id, t.bot_id, t.state.as_str(), t.created_at, serde_json::to_string(t)?],
    )?;
    Ok(())
}

fn put_event(db: &Connection, e: &EventRow) -> Result<()> {
    db.execute(
        "UPDATE trigger_events SET disposition = ?2, task_id = ?3, data = ?4 WHERE id = ?1",
        params![e.id, e.disposition.as_str(), e.task_id, serde_json::to_string(e)?],
    )?;
    Ok(())
}

/// false: the key is already there (the earlier attempt stands)
fn put_outbox(db: &Connection, o: &OutboxRow) -> Result<bool> {
    let n = db.execute(
        "INSERT OR IGNORE INTO outbox (key, instance_id, state, next_at, created_at, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![o.key, o.instance_id, o.state, o.next_at, o.created_at, serde_json::to_string(o)?],
    )?;
    Ok(n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bot(id: &str) -> BotConfig {
        let mut c: BotConfig = serde_json::from_value(json!({"name": "b", "bot": {"host": "local", "tool": "claude"}})).unwrap();
        c.id = id.into();
        c
    }

    #[test]
    fn bots_tasks_events_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("bots.db")).unwrap();
        s.save_bot(&bot("b1"), 1).unwrap();
        s.set_bot_session("b1", Some(&SessionRef { host: "local".into(), session_id: "s".into() })).unwrap();
        assert_eq!(s.bot("b1").unwrap().session.unwrap().session_id, "s");
        assert_eq!(s.add_prompt("b1", 0, &Default::default(), &[], "form", 1).unwrap(), 1);
        assert_eq!(s.add_prompt("b1", 1, &Default::default(), &[], "ai", 2).unwrap(), 2);
        assert_eq!(s.prompts("b1").unwrap()[0].origin, "ai");

        let e = EventRow { id: "e1".into(), instance_id: "i".into(), bot_id: "b1".into(), key: "k".into(), at: 5, disposition: EventDisposition::Queued, ..Default::default() };
        assert!(s.add_event(&e).unwrap());
        // Same source key for the same Bot is a duplicate
        assert!(!s.add_event(&EventRow { id: "e2".into(), ..e.clone() }).unwrap());
        assert_eq!(s.events("b1", None, 10, None).unwrap().len(), 1);
        assert_eq!(s.events("b1", None, 10, Some(EventDisposition::Queued)).unwrap().len(), 1);
        assert!(s.events("b1", None, 10, Some(EventDisposition::Ignored)).unwrap().is_empty());

        let t = TaskRow { id: "t1".into(), bot_id: "b1".into(), state: TaskState::Working, created_at: 10, ..Default::default() };
        s.save_task(&t).unwrap();
        assert_eq!(s.active_tasks().unwrap().len(), 1);
        s.save_task(&TaskRow { state: TaskState::Done, ..t }).unwrap();
        assert!(s.active_tasks().unwrap().is_empty());
        assert_eq!(s.tasks_since("b1", 0).unwrap(), 1);
        let (ev, ts) = s.activity_since("b1", 0).unwrap();
        assert_eq!((ev, ts), (vec![(5, "queued".to_string())], vec![(10, "done".to_string())]));

        s.add_attention(&Attention { id: "a".into(), bot_id: "b1".into(), task_id: Some("t1".into()), text: "?".into(), urgency: "normal".into(), at: 1 }).unwrap();
        assert_eq!(s.attention(None).unwrap().len(), 1);
        s.resolve_attention(None, Some("t1"), 2).unwrap();
        assert!(s.attention(Some("b1")).unwrap().is_empty());

        let o = OutboxRow { key: "k1".into(), instance_id: "i".into(), kind: "reply".into(), text: "hi".into(), state: "pending".into(), next_at: 5, created_at: 1, ..Default::default() };
        assert!(s.outbox_add(&o).unwrap());
        assert!(!s.outbox_add(&o).unwrap());
        assert_eq!(s.outbox_due(4).unwrap().len(), 0);
        assert_eq!(s.outbox_due(5).unwrap().len(), 1);
        s.outbox_save(&OutboxRow { state: "sent".into(), ..o }).unwrap();
        assert!(s.outbox_due(10).unwrap().is_empty());
        assert_eq!(s.outbox_get("k1").unwrap().state, "sent");
        s.purge_instance("i").unwrap();
        assert!(s.outbox(None, None, 10).unwrap().is_empty());

        let o2 = OutboxRow { key: "k2".into(), instance_id: "i2".into(), kind: "notify".into(), bot_id: Some("b1".into()), text: "bye".into(), state: "pending".into(), next_at: 5, created_at: 2, ..Default::default() };
        assert!(s.outbox_add(&o2).unwrap());
        assert_eq!(s.outbox(None, Some("b1"), 10).unwrap().len(), 1);
        assert!(s.outbox(None, Some("other"), 10).unwrap().is_empty());
        assert_eq!(s.bot_tasks("b1").unwrap().len(), 1);

        s.save_memory("b1", None, "", "Keep replies brief", "owner", 10).unwrap();
        s.save_memory("b1", None, "local:/repo", "Build on Windows", "task", 11).unwrap();
        assert_eq!(s.memories("b1", None).unwrap().len(), 2);

        s.delete_bot("b1").unwrap();
        assert!(s.bots().unwrap().is_empty());
        assert!(s.tasks(None, 10).unwrap().is_empty());
        assert!(s.bot_tasks("b1").unwrap().is_empty());
        assert!(s.outbox_due(10).unwrap().is_empty());
        assert!(s.memories("b1", None).unwrap().is_empty());
    }

    #[test]
    fn memories_scope_isolation_dedupe_and_capacity_limits() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("bots.db")).unwrap();
        s.save_bot(&bot("b1"), 1).unwrap();

        let m1 = s.save_memory("b1", None, "", "Short Chinese replies", "review", 10).unwrap();
        // Exact dedupe keeps id and upgrades source rank (owner > review)
        let m1_dup = s.save_memory("b1", None, "", "Short Chinese replies", "owner", 20).unwrap();
        assert_eq!(m1.id, m1_dup.id);
        assert_eq!(m1_dup.source, "owner");
        assert_eq!(m1_dup.updated_at, 20);

        // Two hosts with the same folder basename never collide
        s.save_memory("b1", None, "local:/git/app", "Linux pitfall", "task", 30).unwrap();
        s.save_memory("b1", None, "mac:/Users/me/app", "macOS pitfall", "task", 31).unwrap();

        let local_mems = s.memories_for_task("b1", "local", "/git/app").unwrap();
        assert_eq!(local_mems.len(), 2);
        assert_eq!(local_mems[0].scope, "");
        assert_eq!(local_mems[1].content, "Linux pitfall");

        let scratch_mems = s.memories_for_task("b1", "local", "").unwrap();
        assert_eq!(scratch_mems.len(), 1);
        assert_eq!(scratch_mems[0].scope, "");

        // Scope capacity guard refuses silent eviction at MEMORY_MAX_SCOPE
        for i in 1..MEMORY_MAX_SCOPE {
            s.save_memory("b1", None, "", &format!("Rule {i}"), "owner", 100 + i as i64).unwrap();
        }
        assert!(s.save_memory("b1", None, "", "Overflow rule", "owner", 999).is_err());

        // Delete frees a slot
        assert!(s.delete_memory("b1", &m1.id).unwrap());
        assert!(s.save_memory("b1", None, "", "Fits now", "owner", 1000).is_ok());

        // PromptRevision stores sops and preserves backward compatibility with legacy JSON without sops
        let sop = Sop { id: "s1".into(), name: "Bug".into(), when: "bug".into(), how: "fix".into(), ask_human: "plan".into(), delivery: "test".into(), ..Default::default() };
        let rev = s.add_prompt("b1", 0, &PromptSections { role: "helper".into(), ..Default::default() }, &[sop.clone()], "bot", 50).unwrap();
        assert_eq!(rev, 1);
        let list = s.prompts("b1").unwrap();
        assert_eq!(list[0].sops, vec![sop]);
        assert_eq!(list[0].sections.role, "helper");

        // Active tasks include `reviewing`
        let rt = TaskRow { id: "tr1".into(), bot_id: "b1".into(), state: TaskState::Reviewing, created_at: 1, ..Default::default() };
        assert!(rt.active());
        s.save_task(&rt).unwrap();
        assert_eq!(s.active_tasks().unwrap().len(), 1);
    }

    #[test]
    fn spawn_writes_task_events_and_ack_together() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("bots.db")).unwrap();
        s.save_bot(&bot("b1"), 1).unwrap();
        let e = EventRow { id: "e1".into(), instance_id: "i".into(), bot_id: "b1".into(), key: "k".into(), at: 5, disposition: EventDisposition::Queued, ..Default::default() };
        s.add_event(&e).unwrap();
        let t = TaskRow { id: "t1".into(), bot_id: "b1".into(), state: TaskState::Queued, created_at: 10, ..Default::default() };
        let spawned = EventRow { disposition: EventDisposition::Spawned, task_id: Some("t1".into()), ..e.clone() };
        let ack = OutboxRow { key: "ack:t1".into(), instance_id: "i".into(), kind: "reply".into(), text: "on it".into(), state: "pending".into(), next_at: 10, created_at: 10, ..Default::default() };
        s.spawn(&t, &[spawned], Some(&ack)).unwrap();
        assert_eq!(s.task("t1").unwrap().state, TaskState::Queued);
        let e = s.event("e1").unwrap();
        assert_eq!((e.disposition, e.task_id.as_deref()), (EventDisposition::Spawned, Some("t1")));
        assert_eq!(s.outbox_due(10).unwrap().len(), 1);

        // A failing write rolls the whole spawn back
        s.db.lock().unwrap().execute_batch("CREATE TRIGGER no_ack BEFORE INSERT ON outbox BEGIN SELECT RAISE(ABORT, 'no'); END").unwrap();
        let t2 = TaskRow { id: "t2".into(), ..t };
        let ack2 = OutboxRow { key: "ack:t2".into(), ..ack };
        assert!(s.spawn(&t2, &[], Some(&ack2)).is_err());
        assert!(s.task("t2").is_err());
    }

    #[test]
    fn bot_inbox_roundtrip_and_atomic_event_insert() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("bots.db")).unwrap();
        s.save_bot(&bot("b1"), 1).unwrap();

        let e1 = EventRow {
            id: "ev1".into(),
            instance_id: "inst1".into(),
            bot_id: "b1".into(),
            key: "k1".into(),
            at: 10,
            disposition: EventDisposition::Queued,
            ..Default::default()
        };
        let (ins, row_id) = s.add_event_with_inbox(&e1, Some("{\"text\":\"hello\"}"), 10).unwrap();
        assert!(ins);
        let id1 = row_id.unwrap();

        // Duplicate event key neither inserts a trigger event nor duplicates bot_inbox
        let (ins2, row_id2) = s.add_event_with_inbox(&EventRow { id: "ev1b".into(), ..e1.clone() }, Some("{\"text\":\"dup\"}"), 11).unwrap();
        assert!(!ins2);
        assert!(row_id2.is_none());
        assert_eq!(s.load_inbox().unwrap().len(), 1);

        // Held event released later transitions event & inserts inbox atomically
        let mut held = EventRow { id: "ev2".into(), key: "k2".into(), disposition: EventDisposition::Held, ..e1.clone() };
        assert_eq!(s.add_event_with_inbox(&held, None, 12).unwrap(), (true, None));
        held.disposition = EventDisposition::Queued;
        let id2 = s.update_event_with_inbox(&held, "{\"text\":\"released\"}", 13).unwrap();
        assert_eq!(s.event("ev2").unwrap().disposition, EventDisposition::Queued);

        let rows = s.load_inbox().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, id1);
        assert_eq!(rows[1].0, id2);

        s.delete_inbox(&[id1]).unwrap();
        assert_eq!(s.load_inbox().unwrap().len(), 1);
        s.delete_bot("b1").unwrap();
        assert!(s.load_inbox().unwrap().is_empty());
    }

    #[test]
    fn claim_approval_is_single_winner_and_preserves_edit() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("bots.db")).unwrap();
        s.save_bot(&bot("b1"), 1).unwrap();

        let ap = ApprovalRow {
            id: "ap1".into(),
            bot_id: "b1".into(),
            kind: "reply".into(),
            state: ApprovalState::Pending,
            instance_id: "i1".into(),
            text: "draft reply".into(),
            created_at: 1,
            ..Default::default()
        };
        s.save_approval(&ap).unwrap();

        let win = s.claim_approval("ap1", ApprovalState::Approved, 50, Some("edited reply")).unwrap().unwrap();
        assert_eq!(win.0.state, ApprovalState::Approved);
        assert_eq!(win.0.text, "edited reply");
        assert_eq!(win.0.original_text.as_deref(), Some("draft reply"));
        assert!(win.1);
        assert_eq!(win.2, "draft reply");

        // Second claim and late expiration both lose cleanly
        assert!(s.claim_approval("ap1", ApprovalState::Approved, 60, None).unwrap().is_none());
        assert!(s.claim_approval("ap1", ApprovalState::Rejected, 60, None).unwrap().is_none());
        assert!(s.expire_approval("ap1", 70).unwrap().is_none());
        assert!(s.claim_approval("ap1", ApprovalState::Pending, 80, None).is_err());
    }

    #[test]
    fn state_enums_roundtrip_legacy_json_and_task_predicates() {
        let dispositions = [
            (EventDisposition::Filtered, "filtered"),
            (EventDisposition::Held, "held"),
            (EventDisposition::Observed, "observed"),
            (EventDisposition::Queued, "queued"),
            (EventDisposition::Delivered, "delivered"),
            (EventDisposition::Attached, "attached"),
            (EventDisposition::Ignored, "ignored"),
            (EventDisposition::Spawned, "spawned"),
        ];
        for (variant, wire) in dispositions {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(wire.parse::<EventDisposition>().unwrap(), variant);
            let encoded = serde_json::to_string(&variant).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<EventDisposition>(&encoded).unwrap(), variant);
        }
        assert!("bogus".parse::<EventDisposition>().is_err());

        let states = [
            (TaskState::Queued, "queued", true, false, false, false, false, true),
            (TaskState::Working, "working", true, true, false, false, true, true),
            (TaskState::NeedsYou, "needsYou", true, true, false, true, true, true),
            (TaskState::Reviewing, "reviewing", true, true, false, true, true, true),
            (TaskState::Ready, "ready", false, false, false, true, true, true),
            (TaskState::Failed, "failed", false, false, true, false, false, false),
            (TaskState::Done, "done", false, false, true, false, false, false),
            (TaskState::Stopped, "stopped", false, false, true, false, false, false),
        ];
        for (variant, wire, active, in_flight, terminal, reopen, bot_close, accepts) in states {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(wire.parse::<TaskState>().unwrap(), variant);
            assert_eq!(variant.is_active(), active);
            assert_eq!(variant.is_in_flight(), in_flight);
            assert_eq!(variant.is_terminal(), terminal);
            assert_eq!(variant.can_reopen(), reopen);
            assert_eq!(variant.can_bot_close(), bot_close);
            assert_eq!(variant.accepts_messages(), accepts);
            let encoded = serde_json::to_string(&variant).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<TaskState>(&encoded).unwrap(), variant);
        }
        assert!("unknown".parse::<TaskState>().is_err());

        let approvals = [
            (ApprovalState::Pending, "pending"),
            (ApprovalState::Approved, "approved"),
            (ApprovalState::Rejected, "rejected"),
            (ApprovalState::Expired, "expired"),
        ];
        for (variant, wire) in approvals {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(wire.parse::<ApprovalState>().unwrap(), variant);
            let encoded = serde_json::to_string(&variant).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<ApprovalState>(&encoded).unwrap(), variant);
        }
        assert!("other".parse::<ApprovalState>().is_err());

        // Legacy JSON produced when these fields were plain strings still deserializes identically
        let legacy_task: TaskRow = serde_json::from_value(json!({
            "id": "t-leg",
            "botId": "b1",
            "host": "local",
            "state": "needsYou",
            "title": "Legacy",
            "createdAt": 1
        }))
        .unwrap();
        assert_eq!(legacy_task.state, TaskState::NeedsYou);
        assert!(legacy_task.active());
    }

    #[test]
    fn update_task_and_attach_event_are_atomic() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("bots.db")).unwrap();
        s.save_bot(&bot("b1"), 1).unwrap();
        s.save_task(&TaskRow { id: "t1".into(), bot_id: "b1".into(), state: TaskState::Working, created_at: 10, ..Default::default() })
            .unwrap();

        // Missing task returns error
        assert!(s.update_task("missing", |_| Ok(Some(()))).is_err());

        // Returning Ok(None) skips write
        let skipped = s
            .update_task("t1", |t| {
                t.hold = true;
                Ok(None::<()>)
            })
            .unwrap();
        assert!(skipped.is_none());
        assert!(!s.task("t1").unwrap().hold);

        // Returning Ok(Some(_)) persists transactionally
        let next = s
            .update_task("t1", |t| {
                t.state = TaskState::NeedsYou;
                t.hold = true;
                Ok(Some(t.state))
            })
            .unwrap();
        assert_eq!(next, Some(TaskState::NeedsYou));
        let loaded = s.task("t1").unwrap();
        assert_eq!(loaded.state, TaskState::NeedsYou);
        assert!(loaded.hold);

        // attach_event_to_task updates trigger_events + tasks together and rolls back on mismatch
        let mut ev = EventRow {
            id: "ev1".into(),
            instance_id: "inst".into(),
            bot_id: "b1".into(),
            key: "k1".into(),
            thread: "th1".into(),
            at: 20,
            disposition: EventDisposition::Queued,
            ..Default::default()
        };
        s.add_event(&ev).unwrap();
        ev.disposition = EventDisposition::Attached;
        ev.task_id = Some("t1".into());
        let updated = s.attach_event_to_task(&ev, "t1").unwrap();
        assert_eq!(updated.threads, vec!["th1".to_string()]);
        assert_eq!(updated.event_ids, vec!["ev1".to_string()]);
        assert_eq!(s.event("ev1").unwrap().disposition, EventDisposition::Attached);

        // Mismatched bot_id or missing task fails without overwriting the event
        let mut bad_ev = EventRow {
            id: "ev2".into(),
            bot_id: "b2".into(),
            key: "k2".into(),
            disposition: EventDisposition::Queued,
            ..ev.clone()
        };
        s.add_event(&bad_ev).unwrap();
        bad_ev.disposition = EventDisposition::Attached;
        assert!(s.attach_event_to_task(&bad_ev, "t1").is_err());
        assert!(s.attach_event_to_task(&bad_ev, "no-such-task").is_err());
        assert_eq!(s.event("ev2").unwrap().disposition, EventDisposition::Queued);
    }

    #[test]
    fn save_bot_tx_backfills_sop_history_and_prevents_id_reuse() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("bots.db")).unwrap();

        // Simulate a legacy Bot before `sop_history` existed: prompt snapshot had s1 (v3) and a task pinned s1 (v4)
        let mut legacy_cfg = bot("b-leg");
        legacy_cfg.sops = vec![];
        s.save_bot(&legacy_cfg, 1).unwrap();
        let hist_sop: Sop = serde_json::from_value(json!({
            "id": "s1",
            "version": 3,
            "name": "Legacy SOP",
            "when": "bug",
            "how": "investigate"
        }))
        .unwrap();
        s.add_prompt("b-leg", 0, &Default::default(), &[hist_sop], "form", 2).unwrap();
        s.save_task(&TaskRow {
            id: "t-old".into(),
            bot_id: "b-leg".into(),
            state: TaskState::Working,
            spec: json!({"sop": "s1", "sopVersion": 4}),
            created_at: 3,
            ..Default::default()
        })
        .unwrap();

        // Adding a new unnamed SOP must backfill s1/v4 and allocate s2 rather than reusing s1
        let mut next_cfg = legacy_cfg.clone();
        next_cfg.sops.push(serde_json::from_value(json!({"name": "New SOP", "when": "w", "how": "h"})).unwrap());
        let saved = s.save_bot_tx(next_cfg, "form", 10, || "unused".into()).unwrap();
        assert_eq!(saved.config.sops[0].id, "s2");
        assert_eq!(saved.config.sops[0].version, 1);

        // Restoring s1 later must bump above historical v4 (at least v5)
        let mut restored = saved.config.clone();
        restored.sops.push(serde_json::from_value(json!({"id": "s1", "version": 1, "name": "Restored", "when": "w1", "how": "h1"})).unwrap());
        let saved2 = s.save_bot_tx(restored, "restore", 20, || "unused".into()).unwrap();
        let s1 = saved2.config.sop_by_id("s1").unwrap();
        assert!(s1.version >= 5, "expected version >= 5, got {}", s1.version);
        assert!(s.kv_get("bot:b-leg", "sop_history").unwrap().is_some());
    }
}
