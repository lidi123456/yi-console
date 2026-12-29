//! Protocol between the Yi Console client and yi-agentd.
//!
//! The transport is newline-delimited JSON (one JSON-RPC 2.0 message per line), over a unix socket / named pipe locally,
//! and over the stdio of SSH exec `yi-agentd bridge` remotely.

pub mod agent;
pub mod media;
pub use agent::*;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 2;
pub const DAEMON_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("YI_CONSOLE_BUILD"));

/// Build time (unix seconds); the client uses it to tell whether the daemon is older than itself
pub fn build_time() -> u64 {
    env!("YI_CONSOLE_BUILD_TIME").parse().unwrap_or(0)
}

// ---------- JSON-RPC envelope ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// Structured localization payload carried on RPC errors (`RpcError.data`) and structured events/status fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorDetail {
    /// Dot-separated i18n key under the `errors` namespace (e.g. "session.notFound", "git.branchNotMerged").
    pub key: String,
    /// Interpolation arguments for i18next; values may themselves be nested `ErrorDetail` JSON objects.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub params: serde_json::Map<String, Value>,
}

impl ErrorDetail {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            params: serde_json::Map::new(),
        }
    }

    pub fn param(mut self, k: impl Into<String>, v: impl Into<Value>) -> Self {
        self.params.insert(k.into(), v.into());
        self
    }

    pub fn param_detail(mut self, k: impl Into<String>, nested: ErrorDetail) -> Self {
        if let Ok(v) = serde_json::to_value(nested) {
            self.params.insert(k.into(), v);
        }
        self
    }

    pub fn param_cause(mut self, k: impl Into<String>, nested: Option<ErrorDetail>, fallback: impl Into<String>) -> Self {
        let v = nested
            .and_then(|d| serde_json::to_value(d).ok())
            .unwrap_or_else(|| Value::String(fallback.into()));
        self.params.insert(k.into(), v);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<ErrorDetail>,
}

pub mod error_codes {
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL: i32 = -32000;
    pub const CONFLICT: i32 = -32001;
    pub const ALREADY_EXISTS: i32 = -32002;
    pub const NOT_FOUND: i32 = -32003;
    pub const PAIRING_INVALID: i32 = -32004;
    pub const BRANCH_NOT_MERGED: i32 = -32005;
    pub const BUSY: i32 = -32006;
    pub const UNSUPPORTED: i32 = -32007;
    pub const UNAUTHORIZED: i32 = -32008;
    pub const FORBIDDEN: i32 = -32009;
    pub const TIMEOUT: i32 = -32010;
    pub const DISCONNECTED: i32 = -32011;
}

/// Typed application error carried across JSON-RPC (`RpcError.code` + `RpcError.data`) and client layers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ErrorDetail>,
}

impl AppError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn coded(code: i32, key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: Some(ErrorDetail::new(key)),
        }
    }

    pub fn i18n(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(error_codes::INTERNAL, key, message)
    }

    pub fn from_rpc(e: RpcError) -> Self {
        Self {
            code: e.code,
            message: e.message,
            detail: e.data,
        }
    }

    pub fn with_detail(mut self, detail: ErrorDetail) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.detail = Some(ErrorDetail::new(key));
        self
    }

    pub fn param(mut self, k: impl Into<String>, v: impl Into<Value>) -> Self {
        if let Some(ref mut d) = self.detail {
            d.params.insert(k.into(), v.into());
        }
        self
    }

    pub fn param_cause(mut self, k: impl Into<String>, nested: Option<ErrorDetail>, fallback: impl Into<String>) -> Self {
        if let Some(ref mut d) = self.detail {
            let v = nested
                .and_then(|nd| serde_json::to_value(nd).ok())
                .unwrap_or_else(|| Value::String(fallback.into()));
            d.params.insert(k.into(), v);
        }
        self
    }

    pub fn key(&self) -> Option<&str> {
        self.detail.as_ref().map(|d| d.key.as_str())
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::coded(
            error_codes::METHOD_NOT_FOUND,
            "common.unknownMethod",
            format!("Unknown method: {method}"),
        )
        .param("method", method)
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_PARAMS, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(error_codes::CONFLICT, message)
    }

    pub fn already_exists(message: impl Into<String>) -> Self {
        Self::new(error_codes::ALREADY_EXISTS, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(error_codes::NOT_FOUND, message)
    }

    pub fn branch_not_merged(message: impl Into<String>) -> Self {
        Self::new(error_codes::BRANCH_NOT_MERGED, message)
    }

    pub fn busy(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(error_codes::BUSY, key, message)
    }

    pub fn unsupported(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(error_codes::UNSUPPORTED, key, message)
    }

    pub fn unauthorized(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(error_codes::UNAUTHORIZED, key, message)
    }

    pub fn forbidden(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(error_codes::FORBIDDEN, key, message)
    }

    pub fn timeout(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(error_codes::TIMEOUT, key, message)
    }

    pub fn disconnected(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self::coded(error_codes::DISCONNECTED, key, message)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

/// A line on the wire may be one of three kinds. Order matters: Request requires id + method
/// and must come before Response, which only requires id.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Message {
    Request(Request),
    Response(Response),
    Notification(Notification),
}

// ---------- Domain model ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolKind {
    Claude,
    Codex,
    Cursor,
    Kiro,
    /// Alibaba's Qoder CLI (qodercli), via ACP
    Qoder,
    /// Tencent's CodeBuddy Code (codebuddy), via ACP
    Codebuddy,
    /// Google's Antigravity CLI (agy), via ACP
    Antigravity,
    /// OpenCode CLI (opencode), via ACP
    Opencode,
    /// Pi coding agent CLI (pi), via native RPC mode
    Pi,
    /// User-configured generic ACP (Agent Client Protocol) coding agent
    Acp,
    /// Any command, terminal mode only
    Shell,
    /// No process: the session page is just the workspace file panel (plus the bottom terminal panel)
    Files,
    /// No AI tool process: isolated web browser session with dedicated cookie/cache container
    Browser,
}

impl ToolKind {
    pub const ALL: [ToolKind; 13] = [
        ToolKind::Claude,
        ToolKind::Codex,
        ToolKind::Cursor,
        ToolKind::Kiro,
        ToolKind::Qoder,
        ToolKind::Codebuddy,
        ToolKind::Antigravity,
        ToolKind::Opencode,
        ToolKind::Pi,
        ToolKind::Acp,
        ToolKind::Shell,
        ToolKind::Files,
        ToolKind::Browser,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ToolKind::Claude => "claude",
            ToolKind::Codex => "codex",
            ToolKind::Cursor => "cursor",
            ToolKind::Kiro => "kiro",
            ToolKind::Qoder => "qoder",
            ToolKind::Codebuddy => "codebuddy",
            ToolKind::Antigravity => "antigravity",
            ToolKind::Opencode => "opencode",
            ToolKind::Pi => "pi",
            ToolKind::Acp => "acp",
            ToolKind::Shell => "shell",
            ToolKind::Files => "files",
            ToolKind::Browser => "browser",
        }
    }

    /// Sessions that never start a coding-tool process (Files, Browser)
    pub fn has_process(&self) -> bool {
        !matches!(self, ToolKind::Files | ToolKind::Browser)
    }

    /// AI coding tools that can manage multiple OAuth / API-key accounts
    pub fn supports_accounts(&self) -> bool {
        !matches!(
            self,
            ToolKind::Opencode | ToolKind::Pi | ToolKind::Acp | ToolKind::Shell | ToolKind::Files | ToolKind::Browser
        )
    }

    /// Multi-provider AI coding tools that manage per-provider credentials (e.g. OpenCode / Pi integrations)
    pub fn supports_provider_auth(&self) -> bool {
        matches!(self, ToolKind::Opencode | ToolKind::Pi)
    }

    pub fn parse(s: &str) -> Option<ToolKind> {
        ToolKind::ALL.into_iter().find(|t| t.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SendDelivery {
    /// Legacy behavior: steer mid-turn when supported and the queue is empty, otherwise queue.
    #[default]
    Auto,
    /// Always queue behind the active turn when busy without interrupting or steering it.
    Queue,
    /// Explicitly steer mid-turn when the tool supports it (falls back to queuing if ineligible).
    Steer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionMode {
    /// Structured: parse the tool's machine interface and render it in the unified chat UI
    Structured,
    /// Terminal: PTY passthrough, rendered with xterm.js
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionStatus {
    Starting,
    Idle,
    Running,
    WaitingPermission,
    /// The tool process has exited; sending a new message resumes automatically
    Exited,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
    /// Tools billed in credits, such as Kiro
    #[serde(default)]
    pub credits: f64,
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cache_read_tokens += o.cache_read_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
        self.cost_usd += o.cost_usd;
        self.credits += o.credits;
    }
}

/// Implement dual-read / dual-write JSON serialization for v1/v2 structs carrying an open
/// `agent: Option<AgentId>` alongside legacy `tool: ToolKind`. Serialized JSON emits `"agent"`
/// plus accurate legacy `"tool"` (and `"acpAgentId"` for custom ACP) so v2 peers, v1 peers,
/// future built-in agents not in `ToolKind`, and SQLite rollbacks all work without precision loss.
macro_rules! impl_agent_wire_compat {
    ($ty:ident, $acp_id_fn:expr) => {
        impl $ty {
            /// Canonical v2 AI agent identifier when this payload represents an AI agent.
            pub fn agent_id(&self) -> Option<AgentId> {
                if let Some(ref a) = self.agent {
                    return Some(a.clone());
                }
                let acp_fn: fn(&$ty) -> Option<&str> = $acp_id_fn;
                AgentId::from_tool_kind(self.tool, acp_fn(self))
            }
        }

        impl Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                struct Inner<'a>(&'a $ty);
                impl Serialize for Inner<'_> {
                    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                        $ty::serialize(self.0, s)
                    }
                }
                let mut v = serde_json::to_value(Inner(self)).map_err(serde::ser::Error::custom)?;
                let acp_fn: fn(&$ty) -> Option<&str> = $acp_id_fn;
                crate::agent::overlay_open_agent_wire(
                    &mut v,
                    self.agent.as_ref(),
                    self.tool,
                    acp_fn(self),
                );
                v.serialize(serializer)
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let mut v = Value::deserialize(deserializer)?;
                crate::agent::normalize_open_agent_object(&mut v)
                    .map_err(serde::de::Error::custom)?;
                $ty::deserialize(v).map_err(serde::de::Error::custom)
            }
        }
    };
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub mode: SessionMode,
    pub cwd: String,
    pub title: String,
    /// True while `title` is an auto-filled fallback from the first user message (not yet manually or AI finalized)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_auto: bool,
    pub status: SessionStatus,
    /// The tool's own session id (claude session_id / codex thread id / ACP sessionId), used to resume
    pub external_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// When the tool process last exited with an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_process_error_at: Option<i64>,
    pub last_seq: i64,
    pub pending_permissions: u32,
    pub usage: Usage,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    /// Percentage of the context window used (0–100), only if the tool reports it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_percent: Option<f64>,
    /// Permission mode: default / acceptEdits / plan / bypass; kept when the session is resumed
    #[serde(default)]
    pub permission_mode: Option<String>,
    /// Thinking level; the tool's default if unset
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Session-local ACP model parameters, including their supported values
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_config_options: Vec<ModelConfigOption>,
    /// The selected model is waiting for an authoritative ACP parameter snapshot.
    #[serde(default)]
    pub model_config_pending: bool,
    /// Pinned in the sidebar
    #[serde(default)]
    pub pinned: bool,
    /// Messages to send once the current turn ends. Kept in the `queues` table, so they survive daemon restarts
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<QueuedMessage>,
    /// The queue is held: nothing is sent when a turn ends until the user resumes it. Why: restart (the daemon restarted
    /// with messages queued), interrupt (the user interrupted the turn), user (paused by hand), handoff (moved here from
    /// the session this one took over)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_paused: Option<String>,
    /// A chat-mode turn was still running when the daemon stopped (its tool process went with it). Set by `restore`,
    /// cleared by the next message or `session.interrupted`. "Resume" on the queue first asks the tool to finish that turn
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart_interrupted: bool,
    /// Tasks the tool runs in the background (in memory only, cleared when the process exits)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_tasks: Vec<BackgroundTask>,
    /// Terminal opened in the session page's bottom panel: id of the chat session it belongs to. Not listed separately in the sidebar; deleted along with the chat
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Shared workspace/worktree directory for persistent bottom-panel terminals. Hidden from the main sidebar like `parent_id`,
    /// but kept alive across session switches, hand-offs, and single-session deletions (cleaned up only on explicit close or worktree removal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_dir: Option<String>,
    /// True when this child session (`parent_id` set) is a hidden side chat started beside the parent thread
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub side_chat: bool,
    /// Number of user messages already in the tool session when switching from chat to terminal mode. Switching back to chat only imports the part after this
    /// (i.e. what was said in the terminal); no value means the session started in terminal mode, and everything is imported on switching back
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_users: Option<u32>,
    /// The tool hit its usage limit; "continue" goes out automatically at `at` (chat mode, Claude / Codex). Persisted, so it survives daemon restarts
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resume: Option<AutoResume>,
    /// Automatic continue stopped automatically (e.g. repeated limit hits); user can restore or dismiss it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resume_paused: Option<AutoResumePaused>,
    /// Usage limit hits in a row since the last turn that ended normally; past the configured threshold no more automatic continues
    #[serde(default, skip_serializing_if = "is_zero")]
    pub limit_hits: u32,
    /// Optional desktop control; disabled again after daemon restart.
    #[serde(default)]
    pub computer_use: bool,
    /// Optional AI browser (`yi_browser`); disabled again after daemon restart.
    #[serde(default)]
    pub browser_use: bool,
    /// Active browser container profile (`bp-...`) bound to `yi_browser` while `browser_use` is enabled (`None` = ephemeral sandbox).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_profile_id: Option<String>,
    /// The oldest approval or question still waiting, so lists (the overview board) can show it without subscribing to
    /// the session. Cleared together with `pending_permissions`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingBrief>,
    /// The current or last chat turn (chat mode only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnInfo>,
    /// Set by a desktop client on a Bot's own session and on the tasks it spawned; absent for ordinary sessions.
    /// The daemon only stores and returns it, so every client can group these sessions under their Bot
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<BotLink>,
    /// MCP servers served by a client through the client MCP bridge (see `ClientMcp`)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub client_mcp: Vec<ClientMcp>,
    /// Extra system prompt; delivered per tool like the computer-use hint (Claude `--append-system-prompt`,
    /// Codex `developerInstructions`, ACP tools a `<system-reminder>` before the first prompt of a new tool session)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    /// Selected account/profile id for this session (None uses tool's active/default account or system default)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Per-turn hidden git checkpoints (`refs/yi/checkpoints/<sid>/...`) captured around structured turns
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<TurnCheckpoint>,
    /// Metadata for a read-only cross-tool AI code review side chat
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewMeta>,
    /// Metadata for a multi-agent collaboration Worker session (`collab` domain)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collab: Option<CollabWorkerMeta>,
    /// Managed Git worktree bound to this session
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<SessionWorktree>,
    /// Isolated Web Browser session metadata (engine, container profile, tabs)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserSessionMeta>,
    /// Selected custom ACP agent id when `tool == ToolKind::Acp`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agent_id: Option<String>,
    /// Snapshot of the custom ACP agent display name at session creation time
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agent_name: Option<String>,
    /// True when this session was dispatched programmatically by an AI agent
    /// (`yi_console` `session.create` / `session.spawn_side_chat` / `review.start` /
    /// `collab.spawn` / `collab.retry`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ai_dispatched: bool,
    /// True once a human user explicitly took over an AI-dispatched or Bot-task session
    /// by delivering a message from a client RPC, restoring completion notifications and
    /// unread tracking until handed back to a Bot task.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_taken_over: bool,
    /// Number of enabled scheduled tasks (`session_schedules`) belonging to this session.
    /// Derived from `session_schedules` on restore/mutation (never authoritative in `sessions` JSON).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub active_schedule_count: u32,
    /// Total number of scheduled tasks (enabled + paused) belonging to this session.
    /// Always populated (`Some(n)`) by current daemons so frontends can skip `session.schedules.list`
    /// when `Some(0)`, while remaining `None` on older daemons for backwards-compatible fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_count: Option<u32>,
}

impl SessionInfo {
    /// Canonical v2 session kind (`Agent(AgentId)` | `Shell` | `Files` | `Browser`).
    pub fn session_kind(&self) -> Result<SessionKind, &'static str> {
        if let Some(ref a) = self.agent {
            return Ok(SessionKind::Agent(a.clone()));
        }
        SessionKind::from_tool_kind(self.tool, self.acp_agent_id.as_deref())
    }

    /// Canonical string emitted in the wire/disk `"agent"` field (`"claude"`, `"acp:copilot"`, `"shell"`, ...).
    pub fn session_kind_str(&self) -> String {
        if let Some(ref a) = self.agent {
            return a.as_str().to_string();
        }
        crate::agent::canonical_session_kind_str(self.tool, self.acp_agent_id.as_deref())
    }

    /// True when this session originates from an AI-dispatched workflow or a Bot task
    /// (including pre-upgrade `collab` and `bot.role == "task"` records).
    pub fn is_ai_dispatched_source(&self) -> bool {
        self.ai_dispatched
            || self.collab.is_some()
            || self.bot.as_ref().is_some_and(|b| b.role == "task")
    }

    /// True when turn-completion notifications (`EV_NOTIFY` for `TurnEnd` / `rate_limit`)
    /// and automatic unread markers should be suppressed for this session.
    pub fn suppresses_completion_notice(&self) -> bool {
        self.is_ai_dispatched_source() && !self.user_taken_over
    }
}

impl_agent_wire_compat!(SessionInfo, |s| s.acp_agent_id.as_deref());

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BrowserEngine {
    #[default]
    Native,
    Cdp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabState {
    pub id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSessionMeta {
    pub profile_id: String,
    #[serde(default)]
    pub profile_name: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub engine: BrowserEngine,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<BrowserTabState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab: Option<String>,
    #[serde(default = "default_true")]
    pub persist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserProfile {
    pub id: String,
    pub name: String,
    pub color: String,
    #[serde(default)]
    pub is_default: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserProfileView {
    #[serde(flatten)]
    pub profile: BrowserProfile,
    #[serde(default)]
    pub session_count: u32,
    #[serde(default)]
    pub cdp_size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<f64>,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDownload {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// inProgress | completed | canceled | failed
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub received_bytes: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserBookmark {
    pub id: String,
    /// bookmark | folder
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub position: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Host-wide custom sidebar ordering persisted in daemon SQLite (`daemon_meta`) and synced across clients.
/// Directory keys are normalized paths (`\` -> `/`, trailing `/` trimmed, Windows drive lowercased).
/// Membership is always authoritative from live sessions (`SessionInfo.pinned`, `cwd`, `tool`);
/// unlisted items (newly created or newly pinned) sort ahead of listed items by `created_at DESC`
/// (or `min(created_at) DESC` for directories).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SidebarOrder {
    /// Monotonic revision bumped on every write for optimistic concurrency control.
    #[serde(default)]
    pub rev: u64,
    /// Custom order of pinned session IDs (shared across directory and time layouts).
    #[serde(default)]
    pub pinned: Vec<String>,
    /// Custom order of normalized directory keys (`normDirPath(projectDir)`).
    #[serde(default)]
    pub dirs: Vec<String>,
    /// Custom order of Web Browser session IDs.
    #[serde(default)]
    pub browsers: Vec<String>,
    /// Custom flat session ID order for ungrouped flat layout (retains pinned and folded sessions
    /// so unpinning and folding preserve exact slots).
    #[serde(default)]
    pub flat: Vec<String>,
    /// Custom flat session ID order per normalized directory key (retains pinned and folded sessions
    /// so unpinning and folding preserve exact slots; worktree cards derive position from their topmost member).
    #[serde(default)]
    pub groups: std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SidebarOrderScope {
    Pinned,
    Dirs,
    Browsers,
    Dir,
    Flat,
    All,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarOrderSetParams {
    pub scope: SidebarOrderScope,
    /// Required when `scope == SidebarOrderScope::Dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Ordered IDs (session IDs or normalized directory keys) for single-scope updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<String>>,
    /// Full snapshot used only with `scope == SidebarOrderScope::All` (for one-time legacy migration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<SidebarOrder>,
    /// Clears the target scope (or all scopes when `scope == All`) back to creation-time defaults.
    #[serde(default)]
    pub reset: bool,
    /// Optional optimistic lock revision; rejected with `error_codes::CONFLICT` if daemon rev differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_rev: Option<u64>,
}

/// Scope and filter metadata attached to a read-only AI code review side chat
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReviewMeta {
    /// uncommitted | branch | commits | range
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_uncommitted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_rev: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contiguous: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub included_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_files_count: Option<u32>,
}

/// One structured code review finding (submitted via `yi_console` `review.submit_findings` or parsed from `yi-review-json`)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFinding {
    pub id: String,
    /// high | medium | low
    pub severity: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Persisted disposition for a review finding (`open` | `adopted` | `dismissed`)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFindingDisposition {
    /// open | adopted | dismissed
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
    /// user | ai
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_by: String,
    #[serde(default)]
    pub updated_at: i64,
}

/// Pending high-impact (L2 Confirm) `yi_console` / external MCP action awaiting user approval
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingConsoleConfirm {
    pub confirm_id: String,
    /// Bound session ID for in-session confirms; empty string for unbound external MCP confirms
    pub session_id: String,
    pub domain: String,
    pub action: String,
    pub summary: String,
    #[serde(default)]
    pub args: Value,
    pub created_at: i64,
    /// Stable principal identifier (`session:<sid>` or `ext:<id>`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal_id: Option<String>,
    /// Display/audit name of the external MCP client (absent for in-session calls)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// Effective working directory associated with the pending action
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Effective external tier when the confirm was queued (re-validated against live settings on resolve)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ExternalMcpTier>,
}

/// Managed Git worktree bound to an ordinary session (`~/.yi-console/worktrees/<repo>-<hash>/<name>`)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionWorktree {
    /// Main repository root directory this worktree belongs to (used for sidebar grouping and Apply/Merge target)
    pub repo_root: String,
    /// Branch name checked out in this worktree (e.g. `yi/feat-auth`)
    pub branch: String,
    /// Base branch in the main repository when the worktree was created (e.g. `main`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    /// Base commit OID when the worktree was created
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// True while the branch is still an auto-generated placeholder eligible for automatic semantic rename
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub temporary_branch: bool,
    /// True when the session attached to an existing worktree rather than creating it
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attached: bool,
}

/// One structured turn's hidden git checkpoint pair (pre-turn base and post-turn end when files changed)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TurnCheckpoint {
    /// 1-based turn index within the session
    pub turn: u32,
    /// Sequence number of the turn's UserMessage event
    pub user_seq: i64,
    /// Sequence number of the turn's TurnEnd event once completed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_end_seq: Option<i64>,
    /// Hidden git ref captured before the turn started
    pub base_ref: String,
    /// Hidden git ref captured when the turn ended (absent when no files changed)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ref: Option<String>,
    #[serde(default)]
    pub files_changed: u32,
    #[serde(default)]
    pub added: u64,
    #[serde(default)]
    pub deleted: u64,
    /// When captured during concurrent activity in a shared directory, restricts diff viewing to tool-touched paths
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

/// Context visibility scope granted to a multi-agent collaboration Worker session.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CollabReadScope {
    /// Worker cannot read parent or sibling sessions (strict isolation)
    #[default]
    None,
    /// Worker may read its coordinator/parent session context
    Parent,
    /// Worker may read sibling Worker sessions in the same collaboration family
    Siblings,
    /// Worker may read both its parent session and sibling Workers
    Family,
}

impl CollabReadScope {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "parent" => Some(Self::Parent),
            "siblings" => Some(Self::Siblings),
            "family" => Some(Self::Family),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Parent => "parent",
            Self::Siblings => "siblings",
            Self::Family => "family",
        }
    }
}

/// Metadata attached to a multi-agent collaboration Worker session (`collab` domain).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CollabWorkerMeta {
    pub run_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub attempt_no: u32,
    /// Owner principal ID (`session:<sid>` or `ext:<slug>`)
    pub coordinator_principal_id: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub read_scope: CollabReadScope,
    /// Real parented snapshot commit OID when spawned with `workspaceSource: "working_tree"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_commit: Option<String>,
}

/// Which Bot a session belongs to. Bot state lives inside the daemon (`yi-agentd`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BotLink {
    pub bot_id: String,
    pub bot_name: String,
    /// bot (the Bot's own session) / task (spawned by it)
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Legacy desktop client id (retained optional for backwards-compatible deserialization)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_id: String,
}

/// An MCP server whose tools are implemented by a connected client. The AI tool starts `yi-agentd client-mcp`, which
/// relays `tools/call` through the daemon to the client (`clientMcp.call` / `clientMcp.result`). The tool list is
/// given up front, so the server starts and lists its tools even while the client is offline
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClientMcp {
    /// MCP server name as the model sees it ([A-Za-z0-9_-], must not clash with the host's MCP servers)
    pub name: String,
    pub client_id: String,
    /// MCP tool definitions ({name, description, inputSchema})
    #[serde(default)]
    pub tools: Vec<Value>,
    /// Text returned for a tool call while the client is offline, per tool name; tools not listed fail with an error
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub offline: std::collections::BTreeMap<String, String>,
    /// Optional capability instructions delivered via MCP initialize, system prompt, and ACP reminders (excluded from launch fingerprint)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Summary of a waiting approval / question
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingBrief {
    pub request_id: String,
    pub tool_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_detail: Option<ErrorDetail>,
    /// The concrete command or file path from the request input, truncated
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// command / file / other
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_kind: Option<String>,
    /// When the request came in (ms)
    pub at: i64,
    /// It asks questions (answered on the session page), not a plain approval
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub question: bool,
    /// The approval's options, so it can be answered from a list; empty for questions
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<PermissionOption>,
}

/// One chat turn: from the user message to `turn_end`
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TurnInfo {
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    /// Distinct files the tool reported editing in this turn (from tool call diffs, no git involved)
    #[serde(default, skip_serializing_if = "is_zero")]
    pub files_changed: u32,
    /// The latest tool call of a running turn; cleared when the turn ends. Broadcasts are throttled by the hub
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<TurnActivity>,
    /// The last approval the user rejected in this turn (its command / path, else its title)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TurnActivity {
    /// Tool name as the adapter reports it (Bash, Edit, shell, apply_patch, an ACP kind …)
    pub name: String,
    /// One line, truncated
    pub title: String,
    pub at: i64,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Pending automatic continue after a usage limit
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AutoResume {
    /// When the continue message is sent (ms)
    pub at: i64,
    /// When the tool says the limit resets (ms)
    pub resets_at: i64,
    /// Which limit was hit (five_hour / seven_day / …), if the tool says
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
}

/// Persisted when automatic continue stops automatically (e.g. consecutive limit hits exceeded threshold),
/// so the UI can show a recovery dock and restore auto-continue on demand.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AutoResumePaused {
    /// When the tool says the limit resets (ms), if known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    /// Which limit was hit (five_hour / seven_day / …), if known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
    /// Why automatic continue paused (currently "repeated")
    pub reason: String,
    /// Consecutive usage limit hits recorded when paused
    pub hits: u32,
}

/// Automatic continues in a row before giving up (the limit keeps coming back right after it resets)
pub const MAX_AUTO_RESUMES: u32 = 3;
/// Limits that reset further out than this aren't waited for automatically (same as Claude Code's own auto-continue)
pub const AUTO_RESUME_HORIZON_MS: i64 = 24 * 3600 * 1000;
/// Wait this long after the reset time before continuing, so the first request isn't rejected again
pub const AUTO_RESUME_DELAY_MS: i64 = 60 * 1000;

/// Background tasks: Claude's background shells, background subagents, etc.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTask {
    pub id: String,
    /// Type given by the tool, e.g. local_bash, local_agent, workflow, timer
    pub kind: String,
    pub description: String,
    /// When this machine discovered it (milliseconds)
    pub started_at: i64,
    /// Output is written to this file on the host and can be viewed with fs.read
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    /// True when the tool gives us no way to stop this task from outside (e.g. agy's internal background tasks)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unstoppable: bool,
    /// Parent tool_call id that spawned this background task (links ModernTool rows to taskId)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// Latest tool or step label currently running in a subagent (e.g. "Bash", "Read")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// Short detail for the active step (command / file path / progress summary)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_detail: Option<String>,
    /// Cumulative tool calls executed by this subagent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_uses: Option<u64>,
    /// Cumulative tokens used by this subagent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    /// True when `session.taskEvents` can inspect structured activity for this task
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inspectable: bool,
}

/// Structured read-only activity snapshot for a running or historical subagent (`session.taskEvents`)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct TaskEventsResponse {
    pub task_id: String,
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    /// "running" | "completed" | "failed" | "stopped" | "unknown"
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Plaintext prompt sent to the subagent when available (omitted when encrypted, e.g. Codex v2)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_uses: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    /// True when the backing log file could not be found (e.g. cleaned up by the tool)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing: bool,
    /// True when older events were trimmed to stay within the response cap
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Optional display-only source label (e.g. "subagents/agent-abc.jsonl")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Standard Event timeline rendered directly by ChatView
    pub events: Vec<Event>,
}

impl_agent_wire_compat!(TaskEventsResponse, |_| None);

/// A queued message
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub images: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<String>,
}

/// Trigger kind for a session-scoped scheduled task
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SessionScheduleKind {
    Cron,
    Once,
}

impl SessionScheduleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cron => "cron",
            Self::Once => "once",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cron" => Some(Self::Cron),
            "once" => Some(Self::Once),
            _ => None,
        }
    }
}

/// Behavior when a scheduled task fires while its owning session is busy or paused
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleOverlapPolicy {
    #[default]
    Skip,
    Queue,
}

impl ScheduleOverlapPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Queue => "queue",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "skip" => Some(Self::Skip),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }
}

/// Persistent session-scoped scheduled task owned by `yi-agentd`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSchedule {
    pub id: String,
    pub session_id: String,
    pub name: String,
    pub prompt: String,
    pub kind: SessionScheduleKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub overlap_policy: ScheduleOverlapPolicy,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    #[serde(default)]
    pub run_count: u32,
    #[serde(default)]
    pub consecutive_errors: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_iso: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_by: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_timezone: Option<String>,
}

/// Audit record of one scheduled task firing attempt
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionScheduleRun {
    pub id: String,
    pub schedule_id: String,
    pub session_id: String,
    pub scheduled_at: i64,
    pub triggered_at: i64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub manual: bool,
}

/// Host-computed preview of upcoming trigger times for a cron or one-shot schedule
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SchedulePreviewResult {
    pub kind: SessionScheduleKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron_expr: Option<String>,
    pub next_runs: Vec<i64>,
    pub next_runs_iso: Vec<String>,
    pub host_timezone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_gap_secs: Option<i64>,
}

/// Lightweight summary of a user message in a session, for prompt outline navigation
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UserMessageSummary {
    pub seq: i64,
    pub ts: i64,
    pub text: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub images: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// Scope for session-level user-message content search (`search.sessions`)
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SearchSessionScope {
    /// Ordinary top-level host sessions (excludes child/side chats, bottom workspace terminals, and Bots)
    #[default]
    Host,
    /// Top-level host sessions plus Bot main sessions (excludes child/side chats, workspace terminals, and Bot task sessions)
    All,
}

/// Message role filter for global message search (`search.messages`)
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SearchMessageRole {
    #[default]
    All,
    User,
    Assistant,
}

/// Per-session match returned by `search.sessions` (deduplicated to the latest matching user message)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchHit {
    pub session_id: String,
    pub seq: i64,
    pub ts: i64,
    pub snippet: String,
    pub match_count: u32,
}

/// A slash command or skill provided by the tool
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Argument hint
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hint: String,
    /// Optional item kind ("skill" for tool skills; omitted for regular commands)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Optional human-readable display name for search matching (e.g. Codex interface.displayName)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional origin scope ("repo" | "user" | "system" | "admin")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// A select parameter reported by an ACP tool. Model and permission-mode selectors are handled separately.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelConfigOption {
    pub id: String,
    pub name: String,
    /// ACP category identifies reasoning controls independently of provider-specific parameter ids.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default)]
    pub description: String,
    pub current_value: String,
    pub options: Vec<ModelConfigValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelConfigValue {
    pub value: String,
    pub name: String,
}

/// A model the tool offers
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    /// Value passed to the tool
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The model an alias actually maps to (Claude's opus / sonnet etc.), used to match the session's current model
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolved: String,
    /// Supported thinking levels (low / medium / high / xhigh / max …); empty means not adjustable
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default_effort: String,
}

/// An image in a user message. The file lives in yi-agentd's data directory; fetch the content with session.image
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImageRef {
    pub id: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_text: Option<String>,
    /// Used when the tool provides a unified diff directly
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub id: String,
    pub label: String,
    /// allow_once / allow_always / reject_once / reject_always
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_key: Option<String>,
}

/// A question the AI asks the user (Claude's AskUserQuestion, Codex's requestUserInput, Cursor's ask_question),
/// sent the same way as approvals: PermissionRequest carries questions, and answers come back in answers
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub id: String,
    /// Short title (the header from Claude / Codex)
    #[serde(default)]
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    /// Allow skipping the options and writing free text
    #[serde(default)]
    pub allow_other: bool,
    /// Input isn't echoed (passwords and the like)
    #[serde(default)]
    pub secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswer {
    pub question_id: String,
    /// Selected option ids
    #[serde(default)]
    pub selected: Vec<String>,
    /// Free-text answer
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
}

/// The two fixed option ids for question requests
pub const QUESTION_ANSWER: &str = "answer";
pub const QUESTION_SKIP: &str = "skip";

/// Unified event. `seq` is assigned by yi-agentd; `delta` events aren't persisted and have no seq.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum EventBody {
    UserMessage {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
        /// Who sent it when not the person: `bot-engine` for what the desktop app's Bot engine sends to a Bot or
        /// task session (events, reports, notices), shown as a system note instead of the person's bubble
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
    },
    AssistantText {
        id: String,
        text: String,
    },
    /// Questions attached to the reply `id` that don't block the tool (Codex `request_user_input_async`): the turn
    /// keeps running, and the answer is sent as an ordinary message (steered into the turn if it's still running).
    /// Follows the AssistantText with the same id, which holds the readable text
    AsyncQuestion {
        id: String,
        questions: Vec<Question>,
    },
    /// Streaming chunk, pushed but not persisted; AssistantText holds the final content
    AssistantDelta {
        id: String,
        delta: String,
        /// Per-segment monotonic sequence assigned by `yi-agentd` for race-free snapshot/delta deduplication
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delta_seq: Option<u64>,
        /// Persisted event seq committed before this streaming segment began (for causal snapshot reconciliation)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<i64>,
    },
    Thinking {
        id: String,
        text: String,
    },
    /// Streaming chunk of thinking; like AssistantDelta, pushed but not persisted
    ThinkingDelta {
        id: String,
        delta: String,
        /// Per-segment monotonic sequence assigned by `yi-agentd` for race-free snapshot/delta deduplication
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delta_seq: Option<u64>,
        /// Persisted event seq committed before this streaming segment began (for causal snapshot reconciliation)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<i64>,
    },
    /// Desktop action metadata; images use the session's existing image endpoint.
    ComputerUse {
        action_id: String,
        tool: String,
        status: String,
        message: String,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
    },
    /// AI browser action metadata (`yi_browser`), like ComputerUse plus the page it ended on
    BrowserUse {
        action_id: String,
        tool: String,
        status: String,
        message: String,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        url: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
    },
    /// Personal memory change made or proposed by the AI via `yi_memory`
    Memory {
        /// "saved" | "deleted" | "pending_save" | "pending_delete"
        action: String,
        scope: MemoryScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_name: Option<String>,
        id: String,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
        #[serde(default)]
        mode: MemoryMode,
        /// Revision id in `.history/` for 1-click undo (present on direct save/delete)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo_id: Option<String>,
        /// Pending proposal id (present when host write policy is `confirm`)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_id: Option<String>,
    },
    /// High-impact (L2 Confirm) `yi_console` MCP action proposal or execution record
    ConsoleAction {
        confirm_id: String,
        /// "pending" | "approved" | "rejected" | "executed" | "failed"
        status: String,
        domain: String,
        action: String,
        summary: String,
        #[serde(default)]
        args: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_detail: Option<ErrorDetail>,
    },
    ToolCall {
        id: String,
        name: String,
        title: String,
        #[serde(default)]
        input: Value,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        diffs: Vec<FileDiff>,
    },
    ToolResult {
        id: String,
        output: String,
        #[serde(default)]
        is_error: bool,
    },
    PermissionRequest {
        request_id: String,
        tool_name: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_detail: Option<ErrorDetail>,
        #[serde(default)]
        input: Value,
        options: Vec<PermissionOption>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<Question>,
    },
    PermissionResolved {
        request_id: String,
        option_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        answers: Vec<QuestionAnswer>,
    },
    Plan {
        entries: Vec<PlanEntry>,
        /// The tool keeps this list for the session and can update it after a turn ends.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        session_scoped: bool,
    },
    Status {
        status: SessionStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ErrorDetail>,
    },
    TurnEnd {
        #[serde(default)]
        stop_reason: Option<String>,
        /// Model used for this turn; if the adapter leaves it empty, the hub fills in the session's current model
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Usage {
        usage: Usage,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ErrorDetail>,
    },
    System {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ErrorDetail>,
    },
    /// Context compaction: phase = start / done / failed; trigger = auto / manual (empty if the tool doesn't say)
    Compact {
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pre_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        post_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// Usage limit. phase:
    /// - hit: reported by the adapter (`resets_at` ms and `limit` when known)
    /// - scheduled: the hub will send "continue" at `resume_at`
    /// - skipped: no automatic continue; `reason` = off / unknown / far / repeated
    /// - resumed: "continue" was sent (`reason` = auto / now)
    /// - cancelled: `reason` = user / manual (the user sent a message) / off / busy
    RateLimit {
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A turn was cut off because the daemon stopped (recorded when it starts again)
    Interrupted {
        reason: String,
    },
    /// Continue with another AI agent: `to` true in the original session (the work went to `sessionId`), false in the new
    /// one (it took over from `sessionId`). Dual-writes `"agent"` + legacy `"tool"` (+ `"acpAgentId"`).
    Handoff(HandoffPayload),
    /// /clear: all events before this one were deleted; on receipt the client drops events it holds with a smaller seq
    Cleared {},
    /// Rewind to an earlier user turn: events with `seq >= to_seq` before this event were truncated;
    /// on receipt the client drops events in `[to_seq, ev.seq)` while keeping monotonic `seq`.
    Rewound {
        to_seq: i64,
        turn: u32,
        #[serde(default)]
        files_restored: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo_ref: Option<String>,
    },
    /// Account switched within the same session (manual switch, host-active change, or automatic rate-limit failover)
    AccountSwitched {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_label: Option<String>,
        to_id: String,
        to_label: String,
        /// manual / rate_limit / host_active
        reason: String,
        /// native_resume / summary_injected / fresh
        context_carried: String,
    },
    /// Inline connector setup card emitted by a Bot (`yi_bot.offer_connector`) in its chat timeline
    ConnectorOffer {
        offer_id: String,
        bot_id: String,
        /// Target app group or connector id (e.g. "feishu", "github")
        app: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Compact Bot memory or overnight Tidy-Up receipt emitted on a Bot session timeline
    BotMemoryReceipt {
        bot_id: String,
        /// saved | forgotten | tidy_up | soul_updated
        action: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        added: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        removed: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merged: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archived: Option<u32>,
    },
    /// Inline Bot human-in-the-loop approval card emitted on Bot (and linked Task) chat timelines.
    /// Emitted once on creation (`state = "pending"`) and again on resolution/rejection/expiration,
    /// merged in place by `interaction_id` on the frontend.
    BotInteraction {
        interaction_id: String,
        bot_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        /// reply | send | tool | spawn_task | upgrade_worktree | task_decision | task_ready | config_change | claim_owner | confirm
        interaction_kind: String,
        /// pending | resolved | rejected | expired
        state: String,
        title: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<String>,
        /// Initial editable draft text when `allow_edit` is true (e.g. reply/send drafts)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft_text: Option<String>,
        /// Compact display metadata (e.g. claim_owner sender/connector info, task title, worktree branch)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<BotInteractionOption>,
        #[serde(default)]
        allow_edit: bool,
        #[serde(default)]
        allow_always: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edited_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        comment: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_at: Option<i64>,
    },
}

/// Selectable action button carried on `EventBody::BotInteraction`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BotInteractionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub style: String,
}

impl EventBody {
    /// Wire `"kind"` discriminator matching `#[serde(tag = "kind", rename_all = "snake_case")]`.
    pub fn kind_str(&self) -> &'static str {
        match self {
            EventBody::UserMessage { .. } => "user_message",
            EventBody::AssistantText { .. } => "assistant_text",
            EventBody::AsyncQuestion { .. } => "async_question",
            EventBody::AssistantDelta { .. } => "assistant_delta",
            EventBody::Thinking { .. } => "thinking",
            EventBody::ThinkingDelta { .. } => "thinking_delta",
            EventBody::ComputerUse { .. } => "computer_use",
            EventBody::BrowserUse { .. } => "browser_use",
            EventBody::Memory { .. } => "memory",
            EventBody::ConsoleAction { .. } => "console_action",
            EventBody::ToolCall { .. } => "tool_call",
            EventBody::ToolResult { .. } => "tool_result",
            EventBody::PermissionRequest { .. } => "permission_request",
            EventBody::PermissionResolved { .. } => "permission_resolved",
            EventBody::Plan { .. } => "plan",
            EventBody::Status { .. } => "status",
            EventBody::TurnEnd { .. } => "turn_end",
            EventBody::Usage { .. } => "usage",
            EventBody::Error { .. } => "error",
            EventBody::System { .. } => "system",
            EventBody::Compact { .. } => "compact",
            EventBody::RateLimit { .. } => "rate_limit",
            EventBody::Interrupted { .. } => "interrupted",
            EventBody::Handoff(_) => "handoff",
            EventBody::Cleared {} => "cleared",
            EventBody::Rewound { .. } => "rewound",
            EventBody::AccountSwitched { .. } => "account_switched",
            EventBody::ConnectorOffer { .. } => "connector_offer",
            EventBody::BotMemoryReceipt { .. } => "bot_memory_receipt",
            EventBody::BotInteraction { .. } => "bot_interaction",
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        matches!(self, EventBody::AssistantDelta { .. } | EventBody::ThinkingDelta { .. })
    }

    pub fn assistant_delta(id: impl Into<String>, delta: impl Into<String>) -> Self {
        EventBody::AssistantDelta {
            id: id.into(),
            delta: delta.into(),
            delta_seq: None,
            after_seq: None,
        }
    }

    pub fn thinking_delta(id: impl Into<String>, delta: impl Into<String>) -> Self {
        EventBody::ThinkingDelta {
            id: id.into(),
            delta: delta.into(),
            delta_seq: None,
            after_seq: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        EventBody::Error {
            message: message.into(),
            detail: None,
        }
    }

    pub fn error_coded(detail: ErrorDetail, message: impl Into<String>) -> Self {
        EventBody::Error {
            message: message.into(),
            detail: Some(detail),
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        EventBody::System {
            text: text.into(),
            detail: None,
        }
    }

    pub fn system_coded(detail: ErrorDetail, text: impl Into<String>) -> Self {
        EventBody::System {
            text: text.into(),
            detail: Some(detail),
        }
    }

    pub fn handoff(session_id: impl Into<String>, agent: AgentId, to: bool) -> Self {
        EventBody::Handoff(HandoffPayload::from_agent(session_id, agent, to))
    }

    pub fn handoff_legacy(
        session_id: impl Into<String>,
        tool: ToolKind,
        acp_agent_id: Option<&str>,
        to: bool,
    ) -> Self {
        EventBody::Handoff(HandoffPayload::from_legacy(session_id, tool, acp_agent_id, to))
    }
}

/// One in-progress streaming segment (unfinalized assistant text or thinking) cached in daemon memory
/// so reconnecting, refreshing, or switching sessions restores active output without DB write amplification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStreamSegment {
    pub id: String,
    pub text: String,
    /// Monotonic per-segment delta sequence number (1, 2, 3...) matching `EventBody::*Delta.delta_seq`.
    pub seq: u64,
    /// Persisted event seq already committed before this streaming segment began.
    #[serde(default)]
    pub after_seq: i64,
    /// Daemon wall-clock timestamp (ms) when the first delta of this segment arrived.
    pub started_at: i64,
    /// Set when older bytes were dropped to stay within the in-memory sliding-window budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Snapshot of all currently in-progress streaming segments for a structured session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStreamSnapshot {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub text: Vec<LiveStreamSegment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking: Vec<LiveStreamSegment>,
}

impl LiveStreamSnapshot {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.thinking.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntry {
    pub content: String,
    /// pending / in_progress / completed
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// 0 means a transient event (not persisted)
    pub seq: i64,
    pub ts: i64,
    #[serde(flatten)]
    pub body: EventBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AccountAuthKind {
    #[default]
    Oauth,
    ApiKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AccountIsolation {
    /// Directory and/or env-var isolated: concurrent sessions on one host can use different accounts
    Isolated,
    /// Shared host-level credentials / OS keyring: one account active per host at a time
    #[default]
    HostActive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AccountState {
    #[default]
    Ready,
    NeedsLogin,
    Limited,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyConfig {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub auth_token: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub provider_name: String,
    #[serde(default)]
    pub extra_env: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct AccountProfileView {
    pub id: String,
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub label: String,
    pub auth_kind: AccountAuthKind,
    pub isolation: AccountIsolation,
    pub active: bool,
    #[serde(default)]
    pub in_use_sessions: usize,
    pub allow_auto_failover: bool,
    pub priority: i32,
    #[serde(default)]
    pub identity: AccountIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_config: Option<ApiKeyConfig>,
    #[serde(default)]
    pub state: AccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_i18n: Option<ErrorDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<serde_json::Value>,
    #[serde(default)]
    pub updated_at: i64,
    /// What the tool really authenticates with when it differs from `auth_kind` (Codex: a custom provider selected in config.toml)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<ActualAuth>,
}

impl_agent_wire_compat!(AccountProfileView, |_| None);

/// Codex's `model_provider` in config.toml, when it isn't the built-in OpenAI one: requests go to that provider,
/// so the ChatGPT login in auth.json isn't what the tool uses
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActualAuth {
    /// providerApiKey (key from `env_key`) | providerOpenaiAuth (`requires_openai_auth`, auth.json sent to the provider) | providerNoAuth
    pub method: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_key: Option<String>,
    /// The key the provider needs is available (env var set, or stored in the account)
    #[serde(default)]
    pub key_set: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolNativeStatus {
    pub logged_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_api_key_matched_id: Option<String>,
    #[serde(default)]
    pub has_local_oauth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_i18n: Option<ErrorDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<ActualAuth>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct ToolAccountsSummary {
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub oauth_isolation: AccountIsolation,
    pub supports_oauth: bool,
    pub supports_api_key: bool,
    pub supports_device_auth: bool,
    pub supports_interactive_login: bool,
    pub auto_failover: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_status: Option<ToolNativeStatus>,
    pub accounts: Vec<AccountProfileView>,
    /// Declarative auth and API-key form schema for capability-driven account dialogs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_schema: Option<AgentAuthSchema>,
}

impl_agent_wire_compat!(ToolAccountsSummary, |_| None);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct AccountLoginUpdate {
    pub job_id: String,
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    pub mode: String,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Inline validation error for the current manual input prompt (e.g. OpenCode Clack `■` message)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_error: Option<String>,
    #[serde(default)]
    pub needs_input: bool,
    #[serde(default)]
    pub output: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<ErrorDetail>,
    /// When the device code stops working (ms since the epoch), if the CLI said so
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Multi-provider tools (e.g. OpenCode): integration/provider ID being signed in
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

impl_agent_wire_compat!(AccountLoginUpdate, |_| None);

/// One stored credential belonging to a provider integration of a multi-provider tool (e.g. OpenCode).
/// Secrets are never returned by list RPCs; only a masked preview is exposed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCredentialView {
    pub id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub label: String,
    /// "oauth" | "key" | "external"
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method_id: Option<String>,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_preview: Option<String>,
    #[serde(default)]
    pub updated_at: i64,
}

/// Optional form field collected in-app before launching a provider PTY login flow
/// (e.g. GitHub Enterprise domain for Copilot, or self-hosted GitLab URL).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAuthField {
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// One authentication method offered by a provider integration in the Add dialog.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAuthMethod {
    pub id: String,
    /// "device" | "oauth" | "apiKey" | "terminal"
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<ProviderAuthField>,
}

/// Known provider integration catalog entry for a multi-provider tool (e.g. OpenCode).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCatalogEntry {
    pub id: String,
    pub name: String,
    pub methods: Vec<ProviderAuthMethod>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_vars: Vec<String>,
}

/// Declarative UI copy and fallback command hints for a multi-provider auth panel.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAuthUiHints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_desc_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_placeholder_key: Option<String>,
    /// CLI login prefix for manual terminal fallback (e.g. `"opencode auth login"` / `"pi auth login"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_login_command: Option<String>,
}

/// Response payload for `agents.accounts.providers.list` (and legacy `tools.accounts.providers.list`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct ProviderAuthSummary {
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub credentials: Vec<ProviderCredentialView>,
    pub catalog: Vec<ProviderCatalogEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detected_env_vars: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logins: Vec<AccountLoginUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_hints: Option<ProviderAuthUiHints>,
}

impl_agent_wire_compat!(ProviderAuthSummary, |_| None);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub kind: ToolKind,
    pub available: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    /// Whether structured mode is supported
    pub structured: bool,
    #[serde(default)]
    pub oauth_isolation: AccountIsolation,
    #[serde(default)]
    pub account_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpAgentConfig {
    /// Unique host-local slug (`[a-z0-9_-]{1,64}`)
    pub id: String,
    /// Human-readable display name (e.g. "GitHub Copilot")
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Executable name on PATH or absolute path
    pub command: String,
    /// Full CLI arguments to enter ACP stdio mode
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables (values are redacted to "********" when sent to clients)
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Optional hex/token accent color for UI badges
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Optional CLI command shown when authentication fails (e.g. "copilot login")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_hint: Option<String>,
    /// Pass host/built-in MCP servers into ACP `session/new` / `load` / `resume`
    #[serde(default = "yes")]
    pub pass_mcp_servers: bool,
    /// Explicit ACP `authenticate` methodId; when unset, `authenticate` is never called automatically
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    /// Advanced: extra CLI args appended only when permission mode is `bypass`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bypass_args: Vec<String>,
    /// Advanced: extra env vars injected only when permission mode is `bypass` (redacted to "********")
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub bypass_env: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpAgentInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_hint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpCapabilitiesSummary {
    #[serde(default)]
    pub image: bool,
    #[serde(default)]
    pub load_session: bool,
    #[serde(default)]
    pub resume: bool,
    #[serde(default)]
    pub list: bool,
    #[serde(default)]
    pub http_mcp: bool,
    #[serde(default)]
    pub plan_mode: bool,
    #[serde(default)]
    pub thought_level: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpTestResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
    #[serde(default)]
    pub capabilities: AcpCapabilitiesSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<ErrorDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloResult {
    pub protocol: u32,
    pub daemon_version: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub home: String,
    /// Unified v2 AI Agent descriptors (built-in agents + user-configured custom ACP agents).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentInfo>,
    pub tools: Vec<ToolInfo>,
    /// Detected status of host-configured custom ACP agents
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acp_agents: Vec<AcpAgentInfo>,
    /// Older daemons lack this field; treated as 0 (oldest)
    #[serde(default)]
    pub build_time: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct HistoryEntry {
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub id: String,
    pub cwd: String,
    pub title: String,
    pub updated_at: i64,
    #[serde(default)]
    pub message_count: Option<u64>,
    /// Whether history can be read offline (claude/codex/qoder read files; ACP tools need a resume to view)
    pub readable: bool,
    /// Existing top-level Yi Console session ID already bound to `(tool, id)`, if any
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_session_id: Option<String>,
    /// Main git repository root when `cwd` is inside a linked worktree or subfolder
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Git branch name detected without spawning git
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Source log file size in bytes when known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
    /// Whether this entry belongs to a noisy/temporary directory or empty shell session
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub noise: bool,
}

impl_agent_wire_compat!(HistoryEntry, |_| None);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListResponse {
    pub entries: Vec<HistoryEntry>,
    pub noise_count: usize,
    pub from_cache: bool,
    pub syncing: bool,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryReadResponse {
    pub events: Vec<Event>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct HistoryImportItem {
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub id: String,
    pub cwd: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub updated_at: Option<i64>,
    #[serde(default)]
    pub mode: Option<SessionMode>,
    #[serde(default)]
    pub account_id: Option<String>,
}

impl_agent_wire_compat!(HistoryImportItem, |_| None);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct HistoryImportResultItem {
    #[serde(default, skip_serializing)]
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub external_id: String,
    pub session_id: String,
    pub already_existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<ErrorDetail>,
}

impl_agent_wire_compat!(HistoryImportResultItem, |_| None);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryImportResponse {
    pub results: Vec<HistoryImportResultItem>,
    pub imported: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: i64,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOverride {
    /// Override the executable path
    #[serde(default)]
    pub command: String,
    /// Extra arguments
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSettings {
    /// Host-owned MCP definitions shared by AI chat adapters; an empty tool list selects all AI tools.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Host-owned custom ACP coding agents
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acp_agents: Vec<AcpAgentConfig>,
    /// Per-agent executable and argument overrides (v2 canonical; merged with legacy `tools` on read).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub agents: std::collections::BTreeMap<String, AgentOverride>,
    /// Legacy per-tool overrides kept synchronized for v1 client and rollback compatibility.
    #[serde(default)]
    pub tools: std::collections::BTreeMap<String, ToolOverride>,
    #[serde(default)]
    pub status_line: StatusLineSettings,
    /// Prompt snippets: selectable by typing / in the input box
    #[serde(default)]
    pub snippets: Vec<Snippet>,
    /// Minutes a session can idle before its tool process is ended to save memory; the next message resumes automatically;
    /// 30 minutes if unset, 0 means never release
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_release_minutes: Option<u32>,
    /// Max concurrent chat-mode tool processes; beyond that the least recently used idle process is ended (the next message reconnects automatically);
    /// 5 if unset, 0 means unlimited. Terminal mode doesn't count
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_live_processes: Option<u32>,
    /// Run terminal sessions inside tmux (survives daemon restarts); on if unset, no effect without tmux installed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_tmux: Option<bool>,
    /// After a usage limit, send "continue" automatically once it resets (chat mode, Claude / Codex); on if unset
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resume: Option<bool>,
    /// Consecutive usage limit hits before pausing automatic continue; `MAX_AUTO_RESUMES` (3) if unset, 0 means unlimited
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resume_max_hits: Option<u32>,
    /// UI language last reported by a client (zh / en), used for the automatic continue message
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_lang: Option<String>,
    /// Where `git.worktreeAdd` puts new worktrees (`~` allowed); `~/.yi-console/worktrees` if unset
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_root: Option<String>,
    /// Automatically rename temporary worktree branches from the first prompt or session title; on when unset (legacy compatibility)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_auto_rename: Option<bool>,
    /// Directory / placeholder codename style for newly created worktrees (`nature`, `city`, `short-id`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_codename_style: Option<WorktreeCodenameStyle>,
    /// Automatic branch naming strategy for worktree sessions (`mcp`, `background-cli`, `off`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_naming_mode: Option<WorktreeNamingMode>,
    /// Automatically name untitled sessions on the first turn via MCP (`session.rename`); on when unset
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_auto_rename: Option<bool>,
    /// Allow the session AI to rename its own session title via MCP (`session.rename`); on when unset
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_ai_session_rename: Option<bool>,
    /// Custom naming rules appended to the first-turn session title naming prompt (empty = built-in default)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_naming_prompt: Option<String>,
    /// Allow the session AI to rename its own managed worktree branch via MCP (`worktree.rename`); falls back to `allow_ai_session_rename` -> on when unset
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_ai_worktree_rename: Option<bool>,
    /// Custom naming rules appended to worktree branch naming prompts (MCP & background CLI; empty = built-in Conventional Branch default)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_naming_prompt: Option<String>,
    /// The AI browser (`yi_browser`)
    #[serde(default, skip_serializing_if = "BrowserSettings::is_default")]
    pub browser: BrowserSettings,
    /// Host personal long-term memory (`yi_memory` / `yi_console` `memory.*`)
    #[serde(default, skip_serializing_if = "MemorySettings::is_default")]
    pub memory: MemorySettings,
    /// Unified host control-plane MCP (`yi_console`) governance settings
    #[serde(default, skip_serializing_if = "ConsoleMcpSettings::is_default")]
    pub console_mcp: ConsoleMcpSettings,
}

impl DaemonSettings {
    /// Look up an agent executable/args override, preferring v2 `agents` over legacy `tools`.
    pub fn effective_agent_override(&self, id: &str) -> Option<&AgentOverride> {
        self.agents.get(id).or_else(|| self.tools.get(id))
    }

    /// Return the merged view of all agent overrides (`agents` takes precedence over `tools`).
    pub fn effective_agent_overrides(&self) -> std::collections::BTreeMap<String, AgentOverride> {
        let mut merged = self.tools.clone();
        for (k, v) in &self.agents {
            merged.insert(k.clone(), v.clone());
        }
        merged
    }

    /// Synchronize v2 `agents` and legacy `tools` maps so both v1 and v2 readers stay consistent.
    pub fn sync_agent_tool_mirrors(&mut self) {
        let merged = self.effective_agent_overrides();
        self.agents = merged.clone();
        self.tools = merged;
    }
}

/// Least-privilege capability tier granted to an external MCP client (`yi-agentd mcp`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum ExternalMcpTier {
    /// Inspect authorized host/project status, sessions, git, memory, and notes (no mutations)
    Readonly = 0,
    /// Readonly plus create/manage own sidecar workers & reviews within authorized roots
    #[default]
    Collaborator = 1,
    /// Collaborator plus workspace, terminal, git write, worktree add, browser, and memory/notes writes
    Developer = 2,
    /// Explicitly opt-in host operator controls (approvals, session deletion, worktree removal, desktop, bots)
    Operator = 3,
}

impl ExternalMcpTier {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "readonly" | "read-only" | "read" => Some(Self::Readonly),
            "collaborator" | "collab" => Some(Self::Collaborator),
            "developer" | "dev" => Some(Self::Developer),
            "operator" | "full" => Some(Self::Operator),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Readonly => "readonly",
            Self::Collaborator => "collaborator",
            Self::Developer => "developer",
            Self::Operator => "operator",
        }
    }
}

/// Host-configured external MCP principal override (`principalId = "ext:<id>"`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalMcpPrincipal {
    /// Stable lowercase slug `[a-z0-9_-]{1,64}`
    pub id: String,
    /// Human-readable label shown in UI and audit trails
    #[serde(default)]
    pub name: String,
    /// Disabling immediately revokes live calls and pending external confirmations for this principal
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    /// Maximum tier this principal may ever receive on this host
    #[serde(default)]
    pub max_tier: ExternalMcpTier,
    /// Optional workspace root allowlist overriding host `external.allowedRoots` when non-empty
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_roots: Vec<String>,
    /// Maximum permission mode this principal may delegate to spawned sessions
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_worker_permission_mode: Option<String>,
}

impl Default for ExternalMcpPrincipal {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            max_tier: ExternalMcpTier::Collaborator,
            allowed_roots: Vec::new(),
            max_worker_permission_mode: None,
        }
    }
}

fn default_true_bool() -> bool {
    true
}

/// Host configuration for the standalone external MCP entrypoint (`yi-agentd mcp`).
/// Disabled until opted in; once enabled, local same-user stdio clients work out-of-the-box at
/// `Collaborator` tier (L2 actions still require user confirmation in Overview unless autonomous),
/// with optional `allowedRoots` and per-principal caps for stricter scoping.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalMcpSettings {
    /// Master switch for external local MCP connections (`yi-agentd mcp`; default false)
    #[serde(default)]
    pub enabled: bool,
    /// Allow unregistered local stdio clients to connect under `defaultTier` (default true)
    #[serde(default = "default_true_bool")]
    pub allow_unregistered_stdio: bool,
    /// Default tier granted when a client omits `--tier` (default `collaborator`)
    #[serde(default)]
    pub default_tier: ExternalMcpTier,
    /// Hard ceiling for unregistered local stdio clients regardless of requested `--tier`
    #[serde(default)]
    pub max_stdio_tier: ExternalMcpTier,
    /// Optional workspace root allowlist; empty means any valid directory on this host
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_roots: Vec<String>,
    /// Optional per-client overrides with custom tier or workspace root boundaries
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub principals: Vec<ExternalMcpPrincipal>,
}

impl Default for ExternalMcpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_unregistered_stdio: true,
            default_tier: ExternalMcpTier::Collaborator,
            max_stdio_tier: ExternalMcpTier::Collaborator,
            allowed_roots: Vec::new(),
            principals: Vec::new(),
        }
    }
}

impl ExternalMcpSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleMcpSettings {
    /// Auto-approve high-impact (L2 Confirm) `yi_console` actions without showing a confirmation card
    #[serde(default)]
    pub auto_approve_high_impact: bool,
    /// Optional per-domain allowlist (e.g. ["session", "worktree"]) that runs L2 Confirm actions automatically
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub autonomous_domains: Vec<String>,
    /// External standalone MCP server (`yi-agentd mcp`) policy & registered principals
    #[serde(default, skip_serializing_if = "ExternalMcpSettings::is_default")]
    pub external: ExternalMcpSettings,
}

impl ConsoleMcpSettings {
    pub fn is_default(&self) -> bool {
        !self.auto_approve_high_impact && self.autonomous_domains.is_empty() && self.external.is_default()
    }

    pub fn is_domain_autonomous(&self, domain: &str) -> bool {
        self.auto_approve_high_impact || self.autonomous_domains.iter().any(|d| d == domain)
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeCodenameStyle {
    #[default]
    Nature,
    City,
    ShortId,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeNamingMode {
    #[default]
    Mcp,
    BackgroundCli,
    Off,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum MemoryScope {
    #[default]
    Global,
    Project,
}

impl MemoryScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            MemoryScope::Global => "global",
            MemoryScope::Project => "project",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryMode {
    #[default]
    OnDemand,
    Always,
}

impl MemoryMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            MemoryMode::OnDemand => "on-demand",
            MemoryMode::Always => "always",
        }
    }
}

fn default_memory_write_policy() -> String {
    "direct".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemorySettings {
    /// Master switch for host personal long-term memory (`yi_memory`); enabled by default
    #[serde(default = "yes")]
    pub enabled: bool,
    /// AI write policy: "direct" (save + undo snapshot) | "confirm" (pending review) | "readonly"
    #[serde(default = "default_memory_write_policy")]
    pub write_policy: String,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            write_policy: default_memory_write_policy(),
        }
    }
}

impl MemorySettings {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn normalized_policy(&self) -> &'static str {
        match self.write_policy.trim() {
            "confirm" => "confirm",
            "readonly" => "readonly",
            _ => "direct",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryMeta {
    pub id: String,
    pub scope: MemoryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub mode: MemoryMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEntry {
    #[serde(flatten)]
    pub meta: MemoryMeta,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryProjectInfo {
    pub key: String,
    pub display_name: String,
    pub root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingMemory {
    pub pending_id: String,
    /// "save" | "delete"
    pub action: String,
    pub scope: MemoryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    /// Working directory captured when the proposal was queued so approving a first memory for a 0-memory project writes `project.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub mode: MemoryMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryImportCandidate {
    pub source: String,
    pub path: String,
    pub suggested_scope: MemoryScope,
    pub suggested_id: String,
    pub title: String,
    pub description: String,
    pub suggested_mode: MemoryMode,
    pub content: String,
    pub already_exists: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSettings {
    /// Chrome / Edge / Chromium to use instead of the one found on this host
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_path: Option<String>,
    /// Keep cookies and logins in one shared profile (one session at a time) instead of a fresh one per session
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub persistent_profile: bool,
    /// Hosts pages may reach (`example.com`, `*.example.com`); empty means no limit
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    /// Action categories always refused (`eval`, `upload`, `download`, `network`, `storage`, ...)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_actions: Vec<String>,
    /// Accept invalid HTTPS certificates on every site (localhost always accepts them)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignore_https_errors: bool,
    /// Render a headless browser at 2x so the local live view is sharp on high-DPI screens (SSH / relay views stay small)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hi_dpi: bool,
}

impl BrowserSettings {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    #[default]
    Stdio,
    Http,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// v2 AI Agent selection list; empty (alongside empty `tools`) selects all AI agents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentId>,
    /// Legacy v1 tool selection list kept synchronized for backward compatibility.
    #[serde(default)]
    pub tools: Vec<ToolKind>,
}

impl McpServerConfig {
    /// Return selected AI agents (empty means all AI agents).
    pub fn effective_agents(&self) -> Vec<AgentId> {
        if !self.agents.is_empty() {
            return self.agents.clone();
        }
        self.tools
            .iter()
            .filter_map(|t| AgentId::from_tool_kind(*t, None))
            .collect()
    }

    /// Whether this MCP server is selected for `agent_id`.
    /// - Empty `agents` and empty `tools` applies to all AI agents.
    /// - When `agents` is non-empty, `agents` is authoritative (plus legacy `ToolKind::Acp` wildcard in `tools` for any `acp:<slug>`).
    /// - When `agents` is empty and `tools` is non-empty (e.g. legacy v1 config or wildcard-only `tools: ["acp"]`), matches against `tools`.
    pub fn matches_agent(&self, agent_id: &AgentId) -> bool {
        if self.agents.is_empty() && self.tools.is_empty() {
            return true;
        }
        if !self.agents.is_empty() {
            return self.agents.iter().any(|a| a == agent_id)
                || (agent_id.is_custom_acp() && self.tools.contains(&ToolKind::Acp));
        }
        if let Some(legacy) = agent_id.to_tool_kind() {
            return self.tools.contains(&legacy);
        }
        false
    }

    /// Reconcile dual-field `(agents, tools)` edits against the previously stored config so
    /// single-field updates (from v1 or older v2 editors) stay consistent while preserving
    /// specific custom ACP selections (`acp:<slug>`) separately from the legacy all-ACP
    /// wildcard (`ToolKind::Acp`).
    pub fn reconcile_selection(
        &mut self,
        old: Option<&McpServerConfig>,
        has_agents: bool,
        has_tools: bool,
    ) {
        let dedupe_agents = |agents: &mut Vec<AgentId>| {
            let mut seen = Vec::with_capacity(agents.len());
            agents.retain(|a| {
                if seen.contains(a) {
                    false
                } else {
                    seen.push(a.clone());
                    true
                }
            });
        };
        let tools_from_agents = |agents: &[AgentId], keep_acp_wildcard: bool| -> Vec<ToolKind> {
            let mut out = Vec::new();
            for a in agents {
                // Never widen a specific custom ACP agent (`acp:<slug>`) into the legacy all-ACP
                // wildcard `ToolKind::Acp`; the wildcard is only kept when explicitly requested.
                if a.is_custom_acp() {
                    continue;
                }
                if let Some(tk) = a.to_tool_kind() {
                    if !out.contains(&tk) {
                        out.push(tk);
                    }
                }
            }
            if keep_acp_wildcard && !out.contains(&ToolKind::Acp) {
                out.push(ToolKind::Acp);
            }
            out
        };
        let agents_from_tools = |tools: &[ToolKind]| -> Vec<AgentId> {
            let mut out = Vec::new();
            for &t in tools {
                if let Some(a) = AgentId::from_tool_kind(t, None) {
                    if !out.contains(&a) {
                        out.push(a);
                    }
                }
            }
            out
        };
        match (has_agents, has_tools) {
            (true, false) => {
                dedupe_agents(&mut self.agents);
                self.tools = tools_from_agents(&self.agents, false);
            }
            (false, true) => {
                self.agents = agents_from_tools(&self.tools);
                self.tools = tools_from_agents(&self.agents, self.tools.contains(&ToolKind::Acp));
            }
            (true, true) => {
                dedupe_agents(&mut self.agents);
                let has_acp_wildcard = self.tools.contains(&ToolKind::Acp);
                let expected_tools = tools_from_agents(&self.agents, has_acp_wildcard);
                let mut deduped_tools = Vec::with_capacity(self.tools.len());
                for &t in &self.tools {
                    if !deduped_tools.contains(&t) {
                        deduped_tools.push(t);
                    }
                }
                let already_consistent = expected_tools.len() == deduped_tools.len()
                    && expected_tools.iter().all(|t| deduped_tools.contains(t));
                if already_consistent {
                    self.tools = expected_tools;
                    return;
                }
                let old_agents = old.map(|s| s.agents.as_slice());
                let old_tools = old.map(|s| s.tools.as_slice());
                let agents_changed = old_agents.is_some_and(|oa| oa != self.agents.as_slice());
                let tools_changed = old_tools.is_some_and(|ot| ot != self.tools.as_slice());
                if agents_changed && !tools_changed {
                    self.tools = expected_tools;
                } else if tools_changed && !agents_changed {
                    self.agents = agents_from_tools(&deduped_tools);
                    self.tools = tools_from_agents(&self.agents, has_acp_wildcard);
                } else if !self.agents.is_empty() {
                    self.tools = expected_tools;
                } else {
                    self.tools = deduped_tools;
                }
            }
            (false, false) => {}
        }
    }
}

pub const DEFAULT_IDLE_RELEASE_MINUTES: u32 = 30;
pub const DEFAULT_MAX_LIVE_PROCESSES: u32 = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    pub name: String,
    pub text: String,
}

/// Status line under the session input box
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StatusLineSettings {
    /// Built-in fields, shown in order (model / context / tokens / cost / lastTurn / dir / branch / status / quota …)
    #[serde(default = "default_status_items")]
    pub items: Vec<String>,
    /// Custom format, e.g. `{model} · {branch}{dirty}`; replaces items when non-empty
    #[serde(default)]
    pub template: String,
    /// Custom command: receives JSON in Claude Code statusLine format on stdin; the first line of output is shown in the status line
    #[serde(default)]
    pub command: String,
    /// Without command, Claude sessions reuse the statusLine from ~/.claude/settings.json
    #[serde(default = "yes")]
    pub use_claude: bool,
}

pub fn default_status_items() -> Vec<String> {
    ["model", "context", "branch", "tokens", "cost"].map(String::from).to_vec()
}

impl Default for StatusLineSettings {
    fn default() -> Self {
        StatusLineSettings {
            items: default_status_items(),
            template: String::new(),
            command: String::new(),
            use_claude: true,
        }
    }
}

// ---------- Method name constants, shared by both ends to avoid typos ----------

/// `yi-agentd bridge` (without `--local`, i.e. remote over SSH, or forwarded through a computer to an SSH host) sends this line first after connecting to the daemon,
/// so the daemon treats the connection as remote and refuses local-only methods (fs.open, proxy.setHosts).
/// Deliberately has no id: older daemons ignore it as a bad request instead of replying with a response the client never asked for.
pub const BRIDGE_REMOTE_MARK: &str = r#"{"yiConsolePeer":"ssh"}"#;

pub mod methods {
    pub const HELLO: &str = "hello";
    /// Lightweight liveness check -> {ok: true}
    pub const PING: &str = "ping";
    /// Re-detect installed AI agents and configured custom ACP agents on this host -> Vec<AgentInfo>
    pub const AGENTS_DETECT: &str = "agents.detect";
    /// Probe a draft or saved custom ACP agent configuration -> AcpTestResult
    pub const AGENTS_CUSTOM_TEST: &str = "agents.custom.test";
    /// Legacy v1 alias for `agents.detect`
    pub const TOOLS_DETECT: &str = "tools.detect";
    /// Legacy v1 alias: re-detect configured custom ACP agents on this host -> Vec<AcpAgentInfo>
    pub const ACP_AGENTS: &str = "acp.agents";
    /// Legacy v1 alias for `agents.custom.test`
    pub const ACP_TEST: &str = "acp.test";
    pub const SESSION_LIST: &str = "session.list";
    pub const COMPUTER_USE_STATUS: &str = "computerUse.status";
    pub const COMPUTER_USE_TARGETS: &str = "computerUse.targets";
    pub const SESSION_COMPUTER_USE: &str = "session.computerUse";
    /// Private, locally authenticated MCP proxy traffic; remote peers cannot invoke it.
    pub const COMPUTER_USE_MCP: &str = "computerUse.mcp";
    pub const BROWSER_USE_STATUS: &str = "browserUse.status";
    pub const SESSION_BROWSER_USE: &str = "session.browserUse";
    /// Private, locally authenticated `yi_browser` MCP proxy traffic; remote peers cannot invoke it.
    pub const BROWSER_USE_MCP: &str = "browserUse.mcp";
    /// Watch a session's AI browser on this connection: `browser.frame` / `browser.status` notifications follow
    /// (`sessionId`, optional `maxFps` / `maxWidth` / `quality`). Only the latest frame is kept; the next is sent after
    /// `browser.view.ack`
    pub const BROWSER_VIEW_ATTACH: &str = "browser.view.attach";
    pub const BROWSER_VIEW_DETACH: &str = "browser.view.detach";
    pub const BROWSER_VIEW_ACK: &str = "browser.view.ack";
    /// A person's input on the live view: `events` of mouse / key / text / touch / dialog, in viewport CSS pixels
    pub const BROWSER_VIEW_INPUT: &str = "browser.view.input";
    /// Persistent isolated browser container profiles & standalone `ToolKind::Browser` session operations
    pub const BROWSER_PROFILES_LIST: &str = "browser.profiles.list";
    pub const BROWSER_PROFILES_CREATE: &str = "browser.profiles.create";
    pub const BROWSER_PROFILES_UPDATE: &str = "browser.profiles.update";
    pub const BROWSER_PROFILES_DELETE: &str = "browser.profiles.delete";
    pub const BROWSER_SESSION_UPDATE: &str = "browser.session.update";
    pub const BROWSER_SESSION_TABS: &str = "browser.session.tabs";
    pub const BROWSER_SESSION_COOKIES: &str = "browser.session.cookies";
    pub const BROWSER_SESSION_CLEAR_DATA: &str = "browser.session.clearData";
    pub const BROWSER_SESSION_DOWNLOADS: &str = "browser.session.downloads";
    pub const BROWSER_SESSION_DEVTOOLS: &str = "browser.session.devtools";
    pub const BROWSER_BOOKMARKS_LIST: &str = "browser.bookmarks.list";
    pub const BROWSER_BOOKMARKS_CREATE: &str = "browser.bookmarks.create";
    pub const BROWSER_BOOKMARKS_UPDATE: &str = "browser.bookmarks.update";
    pub const BROWSER_BOOKMARKS_DELETE: &str = "browser.bookmarks.delete";
    pub const SESSION_CREATE: &str = "session.create";
    pub const SESSION_SUBSCRIBE: &str = "session.subscribe";
    pub const SESSION_UNSUBSCRIBE: &str = "session.unsubscribe";
    pub const SESSION_SEND: &str = "session.send";
    pub const SESSION_INTERRUPT: &str = "session.interrupt";
    pub const SESSION_PERMISSION: &str = "session.permission";
    pub const SESSION_KILL: &str = "session.kill";
    pub const SESSION_DELETE: &str = "session.delete";
    /// {sessionIds: string[], deleteProfile?: bool} -> {deleted: string[], missing: string[], failed: [{sessionId, error, errorDetail?}]}
    pub const SESSION_BATCH_DELETE: &str = "session.batchDelete";
    pub const SESSION_RENAME: &str = "session.rename";
    pub const PTY_INPUT: &str = "pty.input";
    pub const PTY_RESIZE: &str = "pty.resize";
    /// {sessionId, lines, cancel?} -> {inTmux, position, history}: scroll the history of a terminal session in tmux
    pub const PTY_SCROLL: &str = "pty.scroll";
    pub const HISTORY_LIST: &str = "history.list";
    pub const HISTORY_READ: &str = "history.read";
    pub const HISTORY_IMPORT: &str = "history.import";
    pub const FS_LIST: &str = "fs.list";
    /// {path, tail?} -> {path, size, modified, truncated, binary, content}; with image: true (≤10MB) or raw: true (any file ≤50MB) returns {path, size, modified, base64}
    pub const FS_READ: &str = "fs.read";
    /// {path, maxInlineOutputBytes?} -> {path, size, modified, etag, content, detachedCount, truncated}: read a `.ipynb` notebook (≤20 MiB) with oversized outputs detached as `__yiOutputRef`
    pub const FS_READ_NOTEBOOK: &str = "fs.readNotebook";
    /// {path, refId, expectedEtag?, sha256?} -> {refId, mime, value, sha256, bytes}: lazily fetch a single detached notebook output
    pub const FS_READ_NOTEBOOK_OUTPUT: &str = "fs.readNotebookOutput";
    /// {path, content, expectedEtag?} -> {path, size, modified, etag}: save a `.ipynb` notebook while losslessly rehydrating unchanged `__yiOutputRef` entries from disk
    pub const FS_WRITE_NOTEBOOK: &str = "fs.writeNotebook";
    /// {path, content, expectModified?, createOnly?} -> {path, size, modified}
    pub const FS_WRITE: &str = "fs.write";
    /// {path}: create a folder
    pub const FS_MKDIR: &str = "fs.mkdir";
    /// {from, to}
    pub const FS_RENAME: &str = "fs.rename";
    /// {path}: delete a file or empty folder
    pub const FS_DELETE: &str = "fs.delete";
    /// Drive list on Windows; ["/"] on other systems
    pub const FS_ROOTS: &str = "fs.roots";
    /// {root, query, caseSensitive?, wholeWord?, regex?, include?, exclude?(comma-separated globs), paths?(only these), replace?, preserveCase?, limit?}
    /// -> {hits: [{path(relative), line, col, len, offset, text, matches:[[col, len, text, replacement?]]}], truncated, files, stat:{path:[modified, size]}}: search file contents
    pub const FS_GREP: &str = "fs.grep";
    /// {same options as fs.grep with replace, files:[{path, stat?, matches?:[[line, col]], content?}], dryRun?}
    /// -> {files:[{path, abs, count, before?, after?, modified?, size?}], skipped:[{path, reason}]}: replace search results
    pub const FS_REPLACE: &str = "fs.replace";
    /// {path, data(base64), overwrite?} -> {path, size, modified}: upload a file
    pub const FS_UPLOAD: &str = "fs.upload";
    /// {path, reveal?}: open with the system default program / reveal in the file manager; local connections only
    pub const FS_OPEN: &str = "fs.open";
    pub const STATS_USAGE: &str = "stats.usage";
    pub const SETTINGS_GET: &str = "settings.get";
    pub const SETTINGS_SET: &str = "settings.set";
    /// Relay pairing & management (refused from daemon-spawned AI agent processes)
    pub const RELAY_PAIRING: &str = "relay.pairing";
    pub const RELAY_CONFIGURE: &str = "relay.configure";
    pub const RELAY_PAIR_START: &str = "relay.pairStart";
    pub const RELAY_CLIENTS: &str = "relay.clients";
    pub const RELAY_REVOKE: &str = "relay.revoke";
    pub const RELAY_RENAME_CLIENT: &str = "relay.renameClient";
    pub const RELAY_RESET: &str = "relay.reset";
    pub const RELAY_INVITE: &str = "relay.invite";
    pub const DAEMON_SHUTDOWN: &str = "daemon.shutdown";
    /// Models available to a session {sessionId} -> {current, models}
    pub const SESSION_MODELS: &str = "session.models";
    /// Switch model {sessionId, model}, effective next turn
    pub const SESSION_SET_MODEL: &str = "session.setModel";
    pub const SESSION_SET_MODEL_CONFIG: &str = "session.setModelConfig";
    pub const SESSION_SET_EFFORT: &str = "session.setEffort";
    /// {sessionId, mode}: switch permission mode, effective immediately while the process runs
    pub const SESSION_SET_PERMISSION_MODE: &str = "session.setPermissionMode";
    /// {sessionId} -> [SlashCommand]: slash commands reported by the tool
    pub const SESSION_COMMANDS: &str = "session.commands";
    /// {sessionId, action, id?, text?, to?}: manage queued messages. With `id`: remove (returns {text} for the input box),
    /// sendNow, edit {text}, move {to: index}. Whole queue: pause, resume (sends the next one if the session is idle), clear
    pub const SESSION_QUEUE: &str = "session.queue";
    /// {sessionId, action: continue | dismiss}: a turn cut off by a daemon restart (`restart_interrupted`); continue
    /// asks the tool to finish it, and queued messages follow after that turn
    pub const SESSION_INTERRUPTED: &str = "session.interrupted";
    /// {sessionId, pinned}
    pub const SESSION_PIN: &str = "session.pin";
    /// {} -> SidebarOrder: fetch host-wide manual sidebar ordering
    pub const SIDEBAR_ORDER_GET: &str = "sidebar.order.get";
    /// SidebarOrderSetParams -> SidebarOrder: update or reset one sidebar order scope with optional `expectedRev` lock
    pub const SIDEBAR_ORDER_SET: &str = "sidebar.order.set";
    /// {sessionId, mode: structured | terminal}: switch the same session between chat and terminal mode, continuing the same tool session
    pub const SESSION_SET_MODE: &str = "session.setMode";
    /// {sessionId, taskId}: stop a background task
    pub const SESSION_STOP_TASK: &str = "session.stopTask";
    /// {sessionId, taskId, limit?} -> TaskEventsResponse: read a subagent's live or historical activity
    pub const SESSION_TASK_EVENTS: &str = "session.taskEvents";
    pub const SESSION_COMPACT: &str = "session.compact";
    /// {sessionId, cols?, rows?}: resume an exited session process
    pub const SESSION_RESUME: &str = "session.resume";
    /// {sessionId}: clear the conversation (/clear): delete the chat history and reset usage; the next message starts a new tool session; the Yi Console session stays
    pub const SESSION_CLEAR: &str = "session.clear";
    /// Rewind a session back to before `targetUserSeq` (optionally restoring workspace files from its pre-turn checkpoint):
    /// {sessionId, targetUserSeq, restoreFiles?} -> {session, restoredPrompt: {text, images}, undoRef?}
    pub const SESSION_REWIND: &str = "session.rewind";
    /// Undo a recent workspace file restore performed by `session.rewind`: {sessionId, undoRef} -> {ok}
    pub const SESSION_REWIND_UNDO: &str = "session.rewindUndo";
    /// {cwd, baseRef, endRef, diff?, paths?} -> {repo, baseRef, endRef, total?, files}: diff between two hidden checkpoint refs
    pub const GIT_REF_DIFF: &str = "git.refDiff";
    /// Inspect repo worktree config (`.yi/worktree.yaml` + `.worktreeinclude`) and script trust state
    pub const GIT_WORKTREE_CONFIG: &str = "git.worktreeConfig";
    /// Trust (by SHA-256) and execute a worktree `setup` or `archive` hook script
    pub const GIT_WORKTREE_RUN_HOOK: &str = "git.worktreeRunHook";
    /// Inspect disk usage and cleanup eligibility of managed worktrees under `worktree_root`
    pub const GIT_WORKTREE_DISK_USAGE: &str = "git.worktreeDiskUsage";
    /// Inspect active merge/rebase/cherry-pick conflict state in a repository
    pub const GIT_CONFLICT_STATUS: &str = "git.conflictStatus";
    /// Abort an in-progress merge, rebase, or cherry-pick
    pub const GIT_CONFLICT_ABORT: &str = "git.conflictAbort";
    /// Inspect GitHub / GitLab forge CLI availability and open PR/MR summary for current branch
    pub const GIT_FORGE_STATUS: &str = "git.forgeStatus";
    /// Create a PR/MR via host `gh` / `glab` CLI
    pub const GIT_PR_CREATE: &str = "git.prCreate";
    /// List CI checks/pipelines for the branch's PR/MR
    pub const GIT_PR_CHECKS: &str = "git.prChecks";
    /// Fetch failed CI check/job log snippet
    pub const GIT_PR_CHECK_LOG: &str = "git.prCheckLog";
    /// List review comments / discussions on the branch's PR/MR
    pub const GIT_PR_COMMENTS: &str = "git.prComments";
    /// Read repository PR template (`.github/pull_request_template.md`, etc.) if present
    pub const GIT_PR_TEMPLATE: &str = "git.prTemplate";
    /// Generate a Conventional Commit message suggestion from staged/selected changes
    pub const GIT_GENERATE_COMMIT_MSG: &str = "git.generateCommitMsg";
    /// Toggle Design Mode element inspection on a CDP browser view: {sessionId, enabled} -> {enabled}
    pub const BROWSER_INSPECT_TOGGLE: &str = "browser.inspect.toggle";
    /// Pick DOM element metadata, computed styles, framework source location, and cropped screenshot at viewport (x, y)
    pub const BROWSER_INSPECT_PICK: &str = "browser.inspect.pick";
    /// The desktop client syncs forwardable SSH hosts to the local yi-agentd (local connections only)
    pub const PROXY_SET_HOSTS: &str = "proxy.setHosts";
    /// Paired devices query the hosts reachable through this machine
    pub const PROXY_LIST: &str = "proxy.list";
    /// First message on a connection: turn it into a passthrough to `yi-agentd bridge` on the target host
    pub const PROXY_CONNECT: &str = "proxy.connect";
    /// First message on a connection {port}: afterwards the connection is relayed as is to 127.0.0.1:port on the host (port forwarding)
    pub const PORT_CONNECT: &str = "port.connect";
    /// {} -> {ports:[{port, addr, pid?, process?}]}: TCP ports listening on the host
    pub const PORTS_LIST: &str = "ports.list";
    /// {root, query, limit} -> [{path, isDir}]: fuzzy-find files by name under a directory (for @ in the input box)
    pub const FS_SEARCH: &str = "fs.search";
    /// {root, path?, line?, col?, symbol?, kind?, pathText?, container?, content?, limit?}
    /// -> {provider, kind, query, atDefinition, locations:[{path, absPath, line, col, len, endLine?, kind, symbol, container?, preview, score, source}]}:
    /// resolve symbol definition(s) or file/import path targets in the workspace
    pub const NAV_DEFINITION: &str = "nav.definition";
    /// {root, path?, line?, col?, symbol, includeDeclaration?, contextLines?, limit?}
    /// -> {provider, symbol, truncated, totalFiles, totalHits, hits:[{path, absPath, line, col, len, text, isDefinition, contextStartLine, context}]}:
    /// find symbol references with surrounding context lines
    pub const NAV_REFERENCES: &str = "nav.references";
    /// {query, limit?, role?} -> [{sessionId, seq, ts, kind, title, tool, cwd, snippet}]: search messages across all sessions
    pub const SEARCH_MESSAGES: &str = "search.messages";
    /// {query, limit?, scope?} -> [{sessionId, seq, ts, snippet, matchCount}]: search sessions by user message content
    pub const SEARCH_SESSIONS: &str = "search.sessions";
    /// {cwd, diff?, paths?} -> {repo, branch, head, total?, files:[{path, status, diff}]}; diff=false skips diffs, paths returns only those files; at most 10000 files, total is set when more were left out
    pub const GIT_CHANGES: &str = "git.changes";
    /// {cwd} -> {branch, ahead, behind, changed} or null when not a git repo. One `git status --porcelain -b` with a
    /// 2 s timeout, no diffs (the overview's project list)
    pub const GIT_STATUS: &str = "git.status";
    /// {cwd, paths}: discard changes to these files
    pub const GIT_DISCARD: &str = "git.discard";
    /// {cwd, paths, message}: commit these files
    pub const GIT_COMMIT: &str = "git.commit";
    /// {cwd, skip?, limit?, query?} -> {repo, commits:[{hash, short, parents, author, time, refs, subject}], more}: commit history of HEAD, newest first
    pub const GIT_LOG: &str = "git.log";
    /// {cwd, hash, paths?} -> {hash, parent, message, author, time, files:[{path, status, added, deleted, diff}]}:
    /// files a commit changed relative to its first parent; diffs only for the files in paths
    pub const GIT_SHOW: &str = "git.show";
    /// {cwd, path, rev} -> {exists, text?, binary, tooLarge, notUtf8}: a file's full content at a revision, for the side-by-side diff.
    /// rev is "HEAD", a commit hash, or a hash followed by "^" (its first parent); path is relative to the repo root
    pub const GIT_BLOB: &str = "git.blob";
    /// {cwd, details?} -> {repo, current, defaultBranch?, worktrees:[{path, head, branch, detached, isMain, isCurrent, bare, prunable, dirtyCount?, upstream?, ahead?, behind?, aheadBase?, merged?}]}: list all worktrees of the repo
    pub const GIT_WORKTREES: &str = "git.worktrees";
    /// {cwd} -> {repo, current, defaultBranch, branches:[{name, current, upstream?, ahead?, behind?, merged?}], remoteBranches:[string]}: list local and remote branches
    pub const GIT_BRANCHES: &str = "git.branches";
    /// {cwd, branch, create?, base?} -> {branch}: switch to an existing (local or remote tracking) branch or create and switch to a new one
    pub const GIT_CHECKOUT: &str = "git.checkout";
    /// {cwd, oldBranch?, newBranch} -> {oldBranch, branch, changed}: rename a local branch via `git branch -m`
    pub const GIT_RENAME_BRANCH: &str = "git.renameBranch";
    /// {cwd, remote?, branch?, setUpstream?, forceWithLease?} -> {branch, remote, output, forceWithLease?}: push the current or specified local branch to its configured upstream or remote
    pub const GIT_PUSH: &str = "git.push";
    /// {cwd, remote?, prune?} -> {output}: fetch updates from remote(s)
    pub const GIT_FETCH: &str = "git.fetch";
    /// {cwd, rebase?} -> {branch, output}: pull remote changes into the current branch
    pub const GIT_PULL: &str = "git.pull";
    /// {cwd, source, target?, mode?} -> {source, target, sameBranch, alreadyUpToDate, commitsAhead, commitsBehind, canFastForward, commitSubjects, sourceDirtyCount, sourceWorktreePath?, targetDirtyCount, targetWorktreePath?, fallbackMainDirty?, targetHasUpstream, targetUpstream?, hasRemote, conflictCheckSupported, hasConflicts, conflictFiles}: dry-run preview of a merge, squash, or rebase without mutating working trees
    pub const GIT_MERGE_PREVIEW: &str = "git.mergePreview";
    /// {cwd, source, target?, squash?, message?, keepConflicts?} -> {source, target, output, alreadyUpToDate?, fastForward?, worktreeless?, conflicts?, operation?, files?}: merge source branch into target (or current) branch
    pub const GIT_MERGE: &str = "git.merge";
    /// {cwd, onto} -> {branch, onto, output}: rebase the current branch onto another ref
    pub const GIT_REBASE: &str = "git.rebase";
    /// {cwd, branch, force?} -> {branch}: delete a local branch
    pub const GIT_BRANCH_DELETE: &str = "git.branchDelete";
    /// {cwd, paths?, deleteBranches?} -> {removed:[string], skipped:[{path, reason}]}: safely remove clean, merged worktrees
    pub const GIT_WORKTREE_PRUNE: &str = "git.worktreePrune";
    /// {cwd, base?, diff?, paths?} -> {repo, branch, base, mergeBase, total?, files:[{path, status, diff, added, deleted}]}:
    /// working tree (including branch commits and untracked files) compared to merge-base(base, HEAD)
    pub const GIT_BRANCH_DIFF: &str = "git.branchDiff";
    /// {cwd, mode, uncommittedFilter?, base?, target?, includeUncommitted?, commits?, range?, diff?, paths?} ->
    /// {repo, mode, branch, base?, target?, targetIsHead?, includeUncommitted?, mergeBase?, baseRev?, endRev?,
    ///  rangeExpr?, contiguous?, commitCount?, counts?, total?, files:[{path, status, diff, added, deleted, size?, binary?, untracked?, staged?}], commits?:[...], error?}:
    /// resolve and list files/stats for a cross-tool code review scope
    pub const GIT_REVIEW_SCOPE: &str = "git.reviewScope";
    /// Parts of the status line computed on the host {sessionId} → {git: {branch, ahead, behind, changed}?, command: {text, source}?, error?}
    pub const SESSION_STATUS_LINE: &str = "session.statusLine";
    /// Page back to older events: {sessionId, beforeSeq, limit} → {events, hasMore}
    pub const SESSION_HISTORY: &str = "session.history";
    /// All user messages in a session (lightweight outline for long-session prompt navigation):
    /// {sessionId} -> {items: [UserMessageSummary]}
    pub const SESSION_USER_MESSAGES: &str = "session.userMessages";
    /// Fetch an image from a user message {sessionId, imageId} -> {mimeType, data(base64)}
    pub const SESSION_IMAGE: &str = "session.image";
    /// Files pasted / dropped into the input box are saved to the session's upload directory; returns the absolute path on the host, and the frontend inserts an @path reference
    pub const SESSION_ATTACH_FILE: &str = "session.attachFile";
    /// {sessionId, path, data(base64)} -> {path, size}: a subsequent chunk of a chunked upload, appended to the file created by attachFile
    pub const SESSION_ATTACH_APPEND: &str = "session.attachAppend";
    /// Continue with another tool: the tool's own session log file {sessionId} -> {path: string | null, hasUser: bool}
    /// (path null when there's no readable file; hasUser: the session has at least one user message)
    pub const SESSION_LOG_FILE: &str = "session.logFile";
    /// Revoke a read grant written by an `@` session reference (`session.send` `readSessions`) or a hand-off
    /// {sessionId, targetId} -> null
    pub const SESSION_REVOKE_READ: &str = "session.revokeRead";
    /// {sessionId} -> [{sessionId, title, tool, status, grantedAt, inherited}]
    pub const SESSION_READ_GRANTS: &str = "session.readGrants";
    /// Budgeted summary of a session for an `@` reference or a hand-off message {sessionId} -> {text}
    pub const SESSION_DIGEST: &str = "session.digest";
    /// Models an AI agent offers (for new sessions) {agent, accountId?, refresh?} -> [ModelOption] | {models, added, changed}
    pub const AGENTS_MODELS: &str = "agents.models";
    /// Cached/probed slash commands & skills an AI agent offers before a session exists
    /// {agent, tool?, acpAgentId?, cwd?, accountId?, mode?, permissionMode?} -> [SlashCommand]
    pub const AGENTS_COMMANDS: &str = "agents.commands";
    /// Dynamic model parameters for the new session page {agent?, model, cwd?} -> [ModelConfigOption]
    pub const AGENTS_MODEL_CONFIG: &str = "agents.modelConfig";
    /// AI agent account quota {agent, accountId?, refresh?}
    pub const AGENTS_QUOTA: &str = "agents.quota";
    /// Quotas across all configured AI agent accounts {agent?, refresh?, refreshInactive?} -> {agents, tools}
    pub const AGENTS_QUOTAS: &str = "agents.quotas";
    /// Multi-account configuration & native auth status {agent?, checkNative?} -> {agents, tools}
    pub const AGENTS_ACCOUNTS_LIST: &str = "agents.accounts.list";
    pub const AGENTS_ACCOUNTS_CAPTURE: &str = "agents.accounts.capture";
    pub const AGENTS_ACCOUNTS_SAVE: &str = "agents.accounts.save";
    pub const AGENTS_ACCOUNTS_DELETE: &str = "agents.accounts.delete";
    pub const AGENTS_ACCOUNTS_ACTIVATE: &str = "agents.accounts.activate";
    pub const AGENTS_ACCOUNTS_SET_POLICY: &str = "agents.accounts.setPolicy";
    pub const AGENTS_ACCOUNTS_LOGIN_START: &str = "agents.accounts.loginStart";
    pub const AGENTS_ACCOUNTS_LOGIN_INPUT: &str = "agents.accounts.loginInput";
    pub const AGENTS_ACCOUNTS_LOGIN_CANCEL: &str = "agents.accounts.loginCancel";
    pub const AGENTS_ACCOUNTS_EXPORT: &str = "agents.accounts.export";
    pub const AGENTS_ACCOUNTS_REVEAL: &str = "agents.accounts.reveal";
    pub const AGENTS_ACCOUNTS_IMPORT: &str = "agents.accounts.import";
    pub const AGENTS_ACCOUNTS_CONVERT: &str = "agents.accounts.convert";
    pub const AGENTS_ACCOUNTS_REORDER: &str = "agents.accounts.reorder";
    pub const AGENTS_ACCOUNTS_TEST: &str = "agents.accounts.test";
    pub const AGENTS_ACCOUNTS_PROVIDERS_LIST: &str = "agents.accounts.providers.list";
    pub const AGENTS_ACCOUNTS_PROVIDERS_SAVE_KEY: &str = "agents.accounts.providers.saveKey";
    pub const AGENTS_ACCOUNTS_PROVIDERS_SWITCH: &str = "agents.accounts.providers.switch";
    pub const AGENTS_ACCOUNTS_PROVIDERS_REMOVE: &str = "agents.accounts.providers.remove";
    pub const AGENTS_ACCOUNTS_PROVIDERS_EXPORT: &str = "agents.accounts.providers.export";
    pub const AGENTS_ACCOUNTS_PROVIDERS_IMPORT: &str = "agents.accounts.providers.import";
    pub const AGENTS_ACCOUNTS_PROVIDERS_LOGIN_START: &str = "agents.accounts.providers.loginStart";
    pub const AGENTS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL: &str = "agents.accounts.providers.loginCancel";
    /// {refresh?} -> {agents, tools, jobs, info}: newest published versions and upgrade jobs
    pub const AGENTS_LATEST: &str = "agents.latest";
    /// {agent} -> {started}: upgrade an AI agent with its own update command; progress arrives as `agents.updating`
    pub const AGENTS_UPDATE: &str = "agents.update";

    /// Legacy v1 aliases for `agents.*` RPCs (kept for backward compatibility)
    /// Models a tool offers (for new sessions) {tool} -> [ModelOption]
    pub const TOOLS_MODELS: &str = "tools.models";
    /// Cursor model parameters for the new session page {model, cwd?} -> [ModelConfigOption]: cached, else read from a
    /// short-lived Cursor process (several seconds); an empty list is a model without parameters
    pub const TOOLS_MODEL_CONFIG: &str = "tools.modelConfig";
    /// Tool account quota {tool, accountId?, refresh?}
    pub const TOOLS_QUOTA: &str = "tools.quota";
    /// Quotas across all configured accounts {tool?, refresh?, refreshInactive?} -> {tools: [...]}
    pub const TOOLS_QUOTAS: &str = "tools.quotas";
    /// Multi-account configuration & current tool status {tool?, checkNative?} -> {tools: [ToolAccountsSummary]}
    pub const TOOLS_ACCOUNTS_LIST: &str = "tools.accounts.list";
    /// Capture current system/default CLI login as an AccountProfile {tool, label?} -> AccountProfileView
    pub const TOOLS_ACCOUNTS_CAPTURE: &str = "tools.accounts.capture";
    /// Create/update API-key profile or update account metadata/failover policy -> AccountProfileView
    pub const TOOLS_ACCOUNTS_SAVE: &str = "tools.accounts.save";
    /// Remove an account profile {tool, accountId}
    pub const TOOLS_ACCOUNTS_DELETE: &str = "tools.accounts.delete";
    /// Activate/set default account for a tool {tool, accountId}
    pub const TOOLS_ACCOUNTS_ACTIVATE: &str = "tools.accounts.activate";
    /// Set per-tool failover policy {tool, autoFailover}
    pub const TOOLS_ACCOUNTS_SET_POLICY: &str = "tools.accounts.setPolicy";
    /// Start an interactive / device-code / OAuth login flow inside Yi Console {tool, mode?, accountId?, label?, token?} -> AccountLoginUpdate
    pub const TOOLS_ACCOUNTS_LOGIN_START: &str = "tools.accounts.loginStart";
    /// Send auth code / callback URL / PTY input to a running login job {jobId, input}
    pub const TOOLS_ACCOUNTS_LOGIN_INPUT: &str = "tools.accounts.loginInput";
    /// Cancel a running login job {jobId}
    pub const TOOLS_ACCOUNTS_LOGIN_CANCEL: &str = "tools.accounts.loginCancel";
    /// Export account credential bundle for cross-host sync {tool, accountId}
    pub const TOOLS_ACCOUNTS_EXPORT: &str = "tools.accounts.export";
    /// Read unredacted API-key config for revealing secrets when editing an account {tool, accountId} -> ApiKeyConfig
    pub const TOOLS_ACCOUNTS_REVEAL: &str = "tools.accounts.reveal";
    /// Import account credential bundle on this host {bundle}
    pub const TOOLS_ACCOUNTS_IMPORT: &str = "tools.accounts.import";
    /// Codex account whose config.toml selects a custom provider {tool, accountId, to: apiKey | oauth} -> AccountProfileView:
    /// apiKey keeps the provider and stores its key; oauth removes `model_provider` so the ChatGPT login is used
    pub const TOOLS_ACCOUNTS_CONVERT: &str = "tools.accounts.convert";
    /// {tool, ids: [accountId]}: new list order; automatic failover tries accounts top to bottom
    pub const TOOLS_ACCOUNTS_REORDER: &str = "tools.accounts.reorder";
    /// {tool, apiConfig, accountId?} -> {ok, models?, error?}: whether an API key profile's endpoint answers
    /// (Claude / Codex / Antigravity: GET the models list). A redacted key falls back to the saved account's
    pub const TOOLS_ACCOUNTS_TEST: &str = "tools.accounts.test";
    /// Multi-provider tool credentials & catalog {tool} -> ProviderAuthSummary (OpenCode)
    pub const TOOLS_ACCOUNTS_PROVIDERS_LIST: &str = "tools.accounts.providers.list";
    /// Save an API key credential for a provider integration {tool, providerId, apiKey, label?, active?} -> ProviderAuthSummary
    pub const TOOLS_ACCOUNTS_PROVIDERS_SAVE_KEY: &str = "tools.accounts.providers.saveKey";
    /// Switch the active credential for a provider integration {tool, providerId, credentialId} -> ProviderAuthSummary
    pub const TOOLS_ACCOUNTS_PROVIDERS_SWITCH: &str = "tools.accounts.providers.switch";
    /// Remove (log out) a credential for a provider integration {tool, providerId, credentialId} -> ProviderAuthSummary
    pub const TOOLS_ACCOUNTS_PROVIDERS_REMOVE: &str = "tools.accounts.providers.remove";
    /// Export stored credentials as JSON bundle {tool, providerId?} -> {bundle}
    pub const TOOLS_ACCOUNTS_PROVIDERS_EXPORT: &str = "tools.accounts.providers.export";
    /// Import credentials JSON bundle {tool, bundle} -> {imported, summary}
    pub const TOOLS_ACCOUNTS_PROVIDERS_IMPORT: &str = "tools.accounts.providers.import";
    /// Start an in-app device-code OAuth login for a provider integration {tool, providerId, method} -> AccountLoginUpdate
    pub const TOOLS_ACCOUNTS_PROVIDERS_LOGIN_START: &str = "tools.accounts.providers.loginStart";
    /// Cancel a running provider login job {jobId} -> AccountLoginUpdate
    pub const TOOLS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL: &str = "tools.accounts.providers.loginCancel";
    /// Switch account in-place inside an existing session {sessionId, accountId, autoContinue?}
    pub const SESSION_SWITCH_ACCOUNT: &str = "session.switchAccount";
    /// {refresh?} -> {tools: {<tool>: {latest?, error?, via?, canUpdate}}, jobs: {<tool>: ToolJob}, info: [ToolInfo]}: the newest published
    /// version of each tool (npm registry, where the tool is published there), how it was installed, and upgrade jobs
    pub const TOOLS_LATEST: &str = "tools.latest";
    /// {tool} -> {started}: upgrade a tool with its own update command; progress arrives as `tools.updating` events
    pub const TOOLS_UPDATE: &str = "tools.update";
    /// Pending automatic continue after a usage limit {sessionId, action: cancel | now}
    pub const SESSION_AUTO_RESUME: &str = "session.autoResume";
    /// List scheduled tasks for a session (or all sessions on host when `sessionId` is omitted)
    pub const SESSION_SCHEDULES_LIST: &str = "session.schedules.list";
    /// Create a session-scoped scheduled task (cron or one-shot)
    pub const SESSION_SCHEDULES_CREATE: &str = "session.schedules.create";
    /// Update a session-scoped scheduled task (enable/disable, edit cron/prompt/policy)
    pub const SESSION_SCHEDULES_UPDATE: &str = "session.schedules.update";
    /// Delete a session-scoped scheduled task
    pub const SESSION_SCHEDULES_DELETE: &str = "session.schedules.delete";
    /// Manually trigger a session-scoped scheduled task right away
    pub const SESSION_SCHEDULES_RUN_NOW: &str = "session.schedules.runNow";
    /// List recent execution history for a session-scoped scheduled task
    pub const SESSION_SCHEDULES_RUNS: &str = "session.schedules.runs";
    /// Validate and preview upcoming run timestamps in host local time
    pub const SESSION_SCHEDULES_PREVIEW: &str = "session.schedules.preview";
    /// The client's UI language {lang: zh | en}, remembered for messages the daemon sends by itself
    pub const SETTINGS_UI_LANG: &str = "settings.uiLang";

    /// {clientId, kind, name}: a client says who it is, so the daemon can call it back (client MCP bridge).
    /// kind: desktop / mobile / web. The latest connection of a clientId wins
    pub const CLIENT_HELLO: &str = "client.hello";
    /// {callId, result?, error?}: a client answers a `clientMcp.call`
    pub const CLIENT_MCP_RESULT: &str = "clientMcp.result";
    /// Private, locally authenticated traffic from `yi-agentd client-mcp`; remote peers cannot invoke it
    pub const CLIENT_MCP_PROXY: &str = "clientMcp.proxy";
    /// {sessionId, clientMcp: [ClientMcp]}: replace the client MCP servers; applies after the current turn
    pub const SESSION_SET_CLIENT_MCP: &str = "session.setClientMcp";
    /// {sessionId, prompt: string | null}: replace the appended system prompt; applies after the current turn
    pub const SESSION_SET_SYSTEM_PROMPT: &str = "session.setSystemPrompt";
    /// {sessionId, bot: BotLink | null}
    pub const SESSION_SET_BOT: &str = "session.setBot";
    /// {cwd, name, branch?, base?, existingBranch?, prepareEnv?} -> {path, branch, repo}: add a worktree for the repo at cwd under the worktree root
    /// (`<root>/<repo name>-<hash>/<name>`), on a new branch (default `yi/<name>`) from base (default HEAD), or checking out an existing branch
    pub const GIT_WORKTREE_ADD: &str = "git.worktreeAdd";
    /// {path, cwd?, force?, deleteBranch?}: remove a worktree made by git.worktreeAdd (under the worktree root) or any linked worktree of `cwd`'s repo
    pub const GIT_WORKTREE_REMOVE: &str = "git.worktreeRemove";
    /// Migrate an existing main-directory session in-place into a new managed Git worktree {sessionId, name?, branch?, base?} -> SessionInfo
    pub const SESSION_ENTER_WORKTREE: &str = "session.enterWorktree";
    /// Rename the Git branch of a session's bound worktree in-place {sessionId, branch} -> SessionInfo
    pub const SESSION_RENAME_WORKTREE: &str = "session.renameWorktree";
    /// -> [{clientId, name}]: desktop apps registered on this machine (`client.hello` over local IPC), whose Notes
    /// extension a phone or yi-web can control through `client.call`
    pub const CLIENTS_LIST: &str = "clients.list";
    /// {clientId, cmd, args} -> the command's result: run a `notes.*` command in that desktop app (remote control).
    /// Not accepted from processes started by this daemon (the AI tools)
    pub const CLIENT_CALL: &str = "client.call";
    /// {callId, result?, error?}: a desktop app answers a `client.call` notification
    pub const CLIENT_RESULT: &str = "client.result";
    /// {event}: a registered desktop app pushes a state change (`notes.changed`, ...) to every connected client
    pub const CLIENT_EVENT: &str = "client.event";
    /// {background: bool, heartbeatSecs?: u64} -> {background: bool}: tell the daemon this client is in background so it suppresses noisy streams
    pub const CLIENT_STATE: &str = "client.state";

    // Daemon-hosted Bot engine, rules, unified interactions, and YCP v1 connector control plane
    /// Private, locally authenticated `yi_bot` / `yi_task` MCP proxy traffic; remote peers cannot invoke it
    pub const BOT_MCP: &str = "bot.mcp";
    pub const BOTS_LIST: &str = "bots.list";
    pub const BOTS_GET: &str = "bots.get";
    pub const BOTS_DEFAULTS: &str = "bots.defaults";
    pub const BOTS_PREVIEW: &str = "bots.preview";
    pub const BOTS_CREATE: &str = "bots.create";
    pub const BOTS_SAVE: &str = "bots.save";
    pub const BOTS_SET_ENABLED: &str = "bots.setEnabled";
    pub const BOTS_DELETE: &str = "bots.delete";
    pub const BOTS_RESTART: &str = "bots.restart";
    pub const BOTS_SEND: &str = "bots.send";
    pub const BOTS_PROMPT_RESTORE: &str = "bots.promptRestore";
    pub const BOTS_PROMPTS: &str = "bots.prompts";
    pub const BOTS_RUN_ROUTINE: &str = "bots.runRoutine";
    pub const BOTS_ROUTINE_RUNS: &str = "bots.routineRuns";
    pub const BOTS_EVENTS: &str = "bots.events";
    pub const BOTS_STATS: &str = "bots.stats";
    pub const BOTS_MEMORIES: &str = "bots.memories";
    pub const BOTS_SAVE_MEMORY: &str = "bots.saveMemory";
    pub const BOTS_DELETE_MEMORY: &str = "bots.deleteMemory";
    pub const BOTS_SAVE_NOTES: &str = "bots.saveNotes";
    pub const BOTS_RESOLVE_ATTENTION: &str = "bots.resolve";
    pub const BOTS_TEST_RULES: &str = "bots.testRules";
    pub const BOTS_FUNNEL: &str = "bots.funnel";
    pub const BOTS_MEMORY_FILES: &str = "bots.memoryFiles";
    pub const BOTS_SAVE_SOUL: &str = "bots.saveSoul";
    pub const BOTS_SAVE_MEMORY_FILE: &str = "bots.saveMemoryFile";
    pub const BOTS_MEMORY_UNDO: &str = "bots.memoryUndo";
    pub const BOTS_MEMORY_TIDY_NOW: &str = "bots.memoryTidyNow";
    pub const BOTS_SUGGESTIONS: &str = "bots.suggestions";
    pub const BOTS_SUGGESTION_ACTION: &str = "bots.suggestionAction";
    pub const BOTS_LOOK_AROUND_NOW: &str = "bots.lookAroundNow";
    pub const BOTS_ADOPT_SESSION: &str = "bots.adoptSession";
    pub const BOTS_RELEASE_SESSION: &str = "bots.releaseSession";
    pub const TASKS_LIST: &str = "tasks.list";
    pub const TASKS_EVENTS: &str = "tasks.events";
    pub const TASKS_STOP: &str = "tasks.stop";
    pub const TASKS_MARK_DONE: &str = "tasks.markDone";
    pub const TASKS_CONTINUE: &str = "tasks.continue";
    pub const TASKS_ANSWER: &str = "tasks.answer";
    pub const TASKS_MANUAL: &str = "tasks.manual";
    pub const TASKS_HAND_BACK: &str = "tasks.handBack";
    pub const TASKS_RETRY: &str = "tasks.retry";
    pub const TASKS_CLEANUP: &str = "tasks.cleanup";
    pub const TASKS_CLEANUP_ENDED: &str = "tasks.cleanupEnded";
    pub const TASKS_DELETE: &str = "tasks.delete";
    pub const TASKS_REMOVE_WORKTREE: &str = "tasks.removeWorktree";
    pub const INTERACTIONS_LIST: &str = "interactions.list";
    pub const INTERACTIONS_RESOLVE: &str = "interactions.resolve";
    pub const CONNECTORS_GATEWAY: &str = "connectors.gateway";
    pub const CONNECTORS_SET_GATEWAY: &str = "connectors.setGateway";
    pub const CONNECTORS_LIST: &str = "connectors.list";
    pub const CONNECTORS_DISCOVER_LOCAL: &str = "connectors.discoverLocal";
    pub const CONNECTORS_CREATE: &str = "connectors.create";
    pub const CONNECTORS_UPDATE: &str = "connectors.update";
    pub const CONNECTORS_DELETE: &str = "connectors.delete";
    pub const CONNECTORS_SET_ENABLED: &str = "connectors.setEnabled";
    pub const CONNECTORS_ROTATE_TOKEN: &str = "connectors.rotateToken";
    pub const CONNECTORS_SAVE_BINDINGS: &str = "connectors.saveBindings";
    pub const CONNECTORS_START_MANAGED: &str = "connectors.startManaged";
    pub const CONNECTORS_STOP_MANAGED: &str = "connectors.stopManaged";
    pub const CONNECTORS_KICK: &str = "connectors.kick";
    pub const CONNECTORS_INSTANCES: &str = "connectors.instances";
    pub const CONNECTORS_SAVE_INSTANCE: &str = "connectors.saveInstance";
    pub const CONNECTORS_DELETE_INSTANCE: &str = "connectors.deleteInstance";
    pub const CONNECTORS_OUTBOX: &str = "connectors.outbox";
    pub const CONNECTORS_RETRY_OUTBOX: &str = "connectors.retryOutbox";
    pub const CONNECTORS_TOOLS: &str = "connectors.tools";
    pub const CONNECTORS_CALL_TOOL: &str = "connectors.callTool";
    pub const CONNECTORS_TEST: &str = "connectors.test";
    pub const CONNECTORS_AUTH: &str = "connectors.auth";
    pub const CONNECTORS_INSTALL: &str = "connectors.install";

    /// Host personal long-term memory (`yi_memory`)
    /// {cwd?, projectKey?} -> {resolvedProject?, projects, global, project, byProject, pending, settings}
    pub const MEMORY_LIST: &str = "memory.list";
    /// {scope, projectKey?, cwd?, id} -> MemoryEntry
    pub const MEMORY_GET: &str = "memory.get";
    /// {scope, projectKey?, cwd?, id, title?, description?, mode?, tags?, content, prevId?} -> {entry, undoId}
    pub const MEMORY_SAVE: &str = "memory.save";
    /// {scope, projectKey?, cwd?, id} -> {undoId}
    pub const MEMORY_DELETE: &str = "memory.delete";
    /// {fromScope, fromProjectKey?, id, toScope, toProjectKey?, cwd?, newId?} -> {entry, undoId}
    pub const MEMORY_MOVE: &str = "memory.move";
    /// {undoId} -> {ok, action, scope, id}
    pub const MEMORY_UNDO: &str = "memory.undo";
    /// {pendingId, approve, scope?, projectKey?, id?, title?, description?, mode?, tags?, content?} -> {ok, entry?}
    pub const MEMORY_RESOLVE_PENDING: &str = "memory.resolvePending";
    /// {cwd?, projectKey?} -> {prompt, project?, alwaysCount, indexCount, omittedCount, bytes}
    pub const MEMORY_PREVIEW: &str = "memory.preview";
    /// {cwd?} -> {candidates, project?}
    pub const MEMORY_SCAN_IMPORT: &str = "memory.scanImport";
    /// {items: [...]} -> {imported, skipped}
    pub const MEMORY_IMPORT: &str = "memory.import";
    /// {projectKey, cwd} -> MemoryProjectInfo
    pub const MEMORY_REBIND_PROJECT: &str = "memory.rebindProject";
    /// Private, locally authenticated `yi_memory` MCP proxy traffic; remote peers cannot invoke it
    pub const MEMORY_MCP: &str = "memory.mcp";
    /// Private, locally authenticated `yi_session` read-only MCP proxy traffic; remote peers cannot invoke it
    pub const SESSION_MCP: &str = "session.mcp";
    /// Private, locally authenticated `yi_review` MCP proxy traffic; remote peers cannot invoke it.
    pub const REVIEW_MCP: &str = "review.mcp";
    /// Private, locally authenticated unified `yi_console` MCP proxy traffic; remote peers cannot invoke it.
    pub const CONSOLE_MCP: &str = "console.mcp";
    /// Local-only standalone external MCP traffic (`yi-agentd mcp`); strictly refused from daemon-spawned AI tools (`from_tool`).
    pub const EXTERNAL_MCP: &str = "external.mcp";
    /// Cancel a specific in-flight MCP request `{connectionId, requestId}` on `console.mcp` or `external.mcp`.
    pub const MCP_CANCEL: &str = "mcp.cancel";
    /// Resolve a pending L2 Confirm `yi_console` action: `{confirmId, approve}` -> `{ok, status, summary?, result?}`
    pub const CONSOLE_RESOLVE_CONFIRM: &str = "console.resolveConfirm";
    /// List pending L2 Confirm `yi_console` actions: `{sessionId?}` -> `[PendingConsoleConfirm]`
    pub const CONSOLE_PENDING_CONFIRMS: &str = "console.pendingConfirms";
    /// Fetch backend-persisted review findings, dispositions, and threads: `{sessionId}` -> `{...}`
    pub const REVIEW_FINDINGS_GET: &str = "review.findings.get";
    /// Update a review finding's disposition (`open` | `adopted` | `dismissed`): `{sessionId, findingId, status, note?, refId?}` -> `{ok}`
    pub const REVIEW_FINDING_RESOLVE: &str = "review.finding.resolve";
    /// Start a cross-tool read-only AI code review side chat from daemon side: `{parentSessionId, scope?, ...}` -> `{session, reviewMeta}`
    pub const REVIEW_START: &str = "review.start";

    // Notifications
    pub const EV_SESSION_EVENT: &str = "session.event";
    pub const EV_SESSION_UPDATED: &str = "session.updated";
    pub const EV_SESSION_REMOVED: &str = "session.removed";
    pub const EV_PTY_OUTPUT: &str = "pty.output";
    pub const EV_NOTIFY: &str = "notify";
    /// v2: {agent, tool, job: ToolJob, line?, agents?, tools?}: an AI agent upgrade started, printed a line, or ended
    pub const EV_AGENTS_UPDATING: &str = "agents.updating";
    /// v2: AccountLoginUpdate: interactive login progress, OAuth link / device code / completion
    pub const EV_AGENTS_ACCOUNT_LOGIN: &str = "agents.accountLogin";
    /// v2: {agents: Vec<AgentInfo>}: detected AI agents or custom ACP agents changed on this host
    pub const EV_AGENTS_UPDATED: &str = "agents.updated";
    /// Legacy v1: {tool, job: ToolJob, line?, tools?}: an upgrade started, printed a line, or ended (then with the re-detected tools)
    pub const EV_TOOLS_UPDATING: &str = "tools.updating";
    /// {agent?, tool?}: account list or active account changed on the host
    pub const EV_ACCOUNTS_UPDATED: &str = "accounts.updated";
    /// Legacy v1: AccountLoginUpdate: interactive login progress, OAuth link / device code / completion
    pub const EV_ACCOUNT_LOGIN: &str = "tools.accountLogin";
    /// {type: "bots.changed" | "bots.notify" | "bots.attention" | "bots.interaction" | "bots.taskUpgraded", ...}
    pub const EV_BOTS_EVENT: &str = "bots.event";
    /// {callId, sessionId, server, tool, arguments}: sent only to the client named in the session's `ClientMcp`;
    /// it answers with `clientMcp.result`
    pub const EV_CLIENT_MCP_CALL: &str = "clientMcp.call";
    /// {callId, cmd, args}: a remote-control command for this desktop app; answered with `client.result`
    pub const EV_CLIENT_CALL: &str = "client.call";
    /// {clientId, event}: a desktop app's state changed (from `client.event`)
    pub const EV_CLIENT_EVENT: &str = "client.event";
    /// {}: a desktop app registered or went away; refetch `clients.list`
    pub const EV_CLIENTS_CHANGED: &str = "clients.changed";
    /// A JPEG frame of a watched AI browser, only to connections that attached
    pub const EV_BROWSER_FRAME: &str = "browser.frame";
    /// Address, tabs, dialog, busy and paused state of a watched AI browser
    pub const EV_BROWSER_STATUS: &str = "browser.status";
    /// {}: host personal memories or pending proposals changed
    pub const EV_MEMORY_CHANGED: &str = "memory.changed";
    /// {sessionId, parentSessionId?}: review findings or dispositions changed
    pub const EV_REVIEW_UPDATED: &str = "review.updated";
    /// {sessionId, confirmId, status}: a pending `yi_console` confirmation changed state
    pub const EV_CONSOLE_CONFIRM_UPDATED: &str = "console.confirmUpdated";
    /// {agents: Vec<AcpAgentInfo>}: host-configured custom ACP agents changed
    pub const EV_ACP_AGENTS_UPDATED: &str = "acp.agentsUpdated";
    /// SidebarOrder: host-wide manual sidebar order changed on this daemon
    pub const EV_SIDEBAR_ORDER_UPDATED: &str = "sidebar.orderUpdated";
    /// {sessionId, schedules: Vec<SessionSchedule>}: scheduled tasks for a session changed
    pub const EV_SCHEDULES_UPDATED: &str = "session.schedulesUpdated";

    /// Returns true if `method` is a privileged account / provider-auth RPC (v2 `agents.accounts.*` or v1 `tools.accounts.*`).
    pub fn is_agent_account_rpc(method: &str) -> bool {
        method.starts_with("agents.accounts.") || method.starts_with("tools.accounts.")
    }

    /// Returns true if `method` belongs to the relay pairing / management control plane.
    pub fn is_relay_rpc(method: &str) -> bool {
        matches!(
            method,
            RELAY_PAIRING
                | RELAY_CONFIGURE
                | RELAY_PAIR_START
                | RELAY_CLIENTS
                | RELAY_REVOKE
                | RELAY_RENAME_CLIENT
                | RELAY_RESET
                | RELAY_INVITE
        )
    }

    /// Map a legacy `tools.*` / `acp.*` method name to its canonical v2 `agents.*` equivalent,
    /// returning `method` unchanged if it is already canonical or belongs to another domain.
    pub fn canonical_agent_method(method: &str) -> &str {
        match method {
            TOOLS_DETECT => AGENTS_DETECT,
            ACP_TEST => AGENTS_CUSTOM_TEST,
            TOOLS_MODELS => AGENTS_MODELS,
            TOOLS_MODEL_CONFIG => AGENTS_MODEL_CONFIG,
            TOOLS_QUOTA => AGENTS_QUOTA,
            TOOLS_QUOTAS => AGENTS_QUOTAS,
            TOOLS_LATEST => AGENTS_LATEST,
            TOOLS_UPDATE => AGENTS_UPDATE,
            TOOLS_ACCOUNTS_LIST => AGENTS_ACCOUNTS_LIST,
            TOOLS_ACCOUNTS_CAPTURE => AGENTS_ACCOUNTS_CAPTURE,
            TOOLS_ACCOUNTS_SAVE => AGENTS_ACCOUNTS_SAVE,
            TOOLS_ACCOUNTS_DELETE => AGENTS_ACCOUNTS_DELETE,
            TOOLS_ACCOUNTS_ACTIVATE => AGENTS_ACCOUNTS_ACTIVATE,
            TOOLS_ACCOUNTS_SET_POLICY => AGENTS_ACCOUNTS_SET_POLICY,
            TOOLS_ACCOUNTS_LOGIN_START => AGENTS_ACCOUNTS_LOGIN_START,
            TOOLS_ACCOUNTS_LOGIN_INPUT => AGENTS_ACCOUNTS_LOGIN_INPUT,
            TOOLS_ACCOUNTS_LOGIN_CANCEL => AGENTS_ACCOUNTS_LOGIN_CANCEL,
            TOOLS_ACCOUNTS_EXPORT => AGENTS_ACCOUNTS_EXPORT,
            TOOLS_ACCOUNTS_REVEAL => AGENTS_ACCOUNTS_REVEAL,
            TOOLS_ACCOUNTS_IMPORT => AGENTS_ACCOUNTS_IMPORT,
            TOOLS_ACCOUNTS_CONVERT => AGENTS_ACCOUNTS_CONVERT,
            TOOLS_ACCOUNTS_REORDER => AGENTS_ACCOUNTS_REORDER,
            TOOLS_ACCOUNTS_TEST => AGENTS_ACCOUNTS_TEST,
            TOOLS_ACCOUNTS_PROVIDERS_LIST => AGENTS_ACCOUNTS_PROVIDERS_LIST,
            TOOLS_ACCOUNTS_PROVIDERS_SAVE_KEY => AGENTS_ACCOUNTS_PROVIDERS_SAVE_KEY,
            TOOLS_ACCOUNTS_PROVIDERS_SWITCH => AGENTS_ACCOUNTS_PROVIDERS_SWITCH,
            TOOLS_ACCOUNTS_PROVIDERS_REMOVE => AGENTS_ACCOUNTS_PROVIDERS_REMOVE,
            TOOLS_ACCOUNTS_PROVIDERS_EXPORT => AGENTS_ACCOUNTS_PROVIDERS_EXPORT,
            TOOLS_ACCOUNTS_PROVIDERS_IMPORT => AGENTS_ACCOUNTS_PROVIDERS_IMPORT,
            TOOLS_ACCOUNTS_PROVIDERS_LOGIN_START => AGENTS_ACCOUNTS_PROVIDERS_LOGIN_START,
            TOOLS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL => AGENTS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL,
            other => other,
        }
    }

    /// Map a canonical v2 notification method to its legacy v1 equivalent when `peer_protocol < 2`.
    pub fn notification_for_protocol(method: &'static str, peer_protocol: u32) -> &'static str {
        if peer_protocol >= 2 {
            return method;
        }
        match method {
            EV_AGENTS_UPDATING => EV_TOOLS_UPDATING,
            EV_AGENTS_ACCOUNT_LOGIN => EV_ACCOUNT_LOGIN,
            EV_AGENTS_UPDATED => EV_ACP_AGENTS_UPDATED,
            other => other,
        }
    }

    /// Returns true if `method` belongs to the daemon-hosted Bot / Connector / Interaction control plane.
    pub fn is_bot_rpc(method: &str) -> bool {
        matches!(
            method,
            BOTS_LIST
                | BOTS_GET
                | BOTS_DEFAULTS
                | BOTS_PREVIEW
                | BOTS_CREATE
                | BOTS_SAVE
                | BOTS_SET_ENABLED
                | BOTS_DELETE
                | BOTS_RESTART
                | BOTS_SEND
                | BOTS_PROMPT_RESTORE
                | BOTS_PROMPTS
                | BOTS_RUN_ROUTINE
                | BOTS_ROUTINE_RUNS
                | BOTS_EVENTS
                | BOTS_STATS
                | BOTS_MEMORIES
                | BOTS_SAVE_MEMORY
                | BOTS_DELETE_MEMORY
                | BOTS_SAVE_NOTES
                | BOTS_RESOLVE_ATTENTION
                | BOTS_TEST_RULES
                | BOTS_FUNNEL
                | BOTS_MEMORY_FILES
                | BOTS_SAVE_SOUL
                | BOTS_SAVE_MEMORY_FILE
                | BOTS_MEMORY_UNDO
                | BOTS_MEMORY_TIDY_NOW
                | BOTS_SUGGESTIONS
                | BOTS_SUGGESTION_ACTION
                | BOTS_LOOK_AROUND_NOW
                | BOTS_ADOPT_SESSION
                | BOTS_RELEASE_SESSION
                | TASKS_LIST
                | TASKS_EVENTS
                | TASKS_STOP
                | TASKS_MARK_DONE
                | TASKS_CONTINUE
                | TASKS_ANSWER
                | TASKS_MANUAL
                | TASKS_HAND_BACK
                | TASKS_RETRY
                | TASKS_CLEANUP
                | TASKS_CLEANUP_ENDED
                | TASKS_DELETE
                | TASKS_REMOVE_WORKTREE
                | INTERACTIONS_LIST
                | INTERACTIONS_RESOLVE
                | CONNECTORS_GATEWAY
                | CONNECTORS_SET_GATEWAY
                | CONNECTORS_LIST
                | CONNECTORS_DISCOVER_LOCAL
                | CONNECTORS_CREATE
                | CONNECTORS_UPDATE
                | CONNECTORS_DELETE
                | CONNECTORS_SET_ENABLED
                | CONNECTORS_ROTATE_TOKEN
                | CONNECTORS_SAVE_BINDINGS
                | CONNECTORS_START_MANAGED
                | CONNECTORS_STOP_MANAGED
                | CONNECTORS_KICK
                | CONNECTORS_INSTANCES
                | CONNECTORS_SAVE_INSTANCE
                | CONNECTORS_DELETE_INSTANCE
                | CONNECTORS_OUTBOX
                | CONNECTORS_RETRY_OUTBOX
                | CONNECTORS_TOOLS
                | CONNECTORS_CALL_TOOL
                | CONNECTORS_TEST
                | CONNECTORS_AUTH
                | CONNECTORS_INSTALL
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_roundtrip() {
        let e = Event {
            seq: 3,
            ts: 1,
            body: EventBody::ToolCall {
                id: "t".into(),
                name: "Bash".into(),
                title: "ls".into(),
                input: serde_json::json!({"command":"ls"}),
                diffs: vec![],
            },
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains("\"kind\":\"tool_call\""));
        let back: Event = serde_json::from_str(&s).unwrap();
        assert_eq!(back.body, e.body);
    }

    #[test]
    fn message_untagged() {
        let m: Message = serde_json::from_str(r#"{"id":1,"result":{"a":1}}"#).unwrap();
        assert!(matches!(m, Message::Response(_)));
        let m: Message = serde_json::from_str(r#"{"id":1,"method":"hello"}"#).unwrap();
        assert!(matches!(m, Message::Request(_)));
        let m: Message = serde_json::from_str(r#"{"method":"x","params":{}}"#).unwrap();
        assert!(matches!(m, Message::Notification(_)));
    }

    #[test]
    fn browser_session_roundtrip() {
        assert_eq!(ToolKind::parse("browser"), Some(ToolKind::Browser));
        assert!(!ToolKind::Browser.has_process());
        assert!(!ToolKind::Browser.supports_accounts());
        let meta = BrowserSessionMeta {
            profile_id: "bp-123".into(),
            profile_name: "测试账号".into(),
            color: "blue".into(),
            engine: BrowserEngine::default(),
            tabs: vec![BrowserTabState {
                id: "tab-1".into(),
                url: "https://example.com".into(),
                title: "Example".into(),
            }],
            active_tab: Some("tab-1".into()),
            persist: true,
        };
        let raw = serde_json::to_string(&meta).unwrap();
        assert!(raw.contains(r#""engine":"native""#));
        let back: BrowserSessionMeta = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, meta);

        let dl = BrowserDownload {
            id: "dl-1".into(),
            name: "report.pdf".into(),
            url: "https://example.com/report.pdf".into(),
            state: "completed".into(),
            path: Some("/tmp/report.pdf".into()),
            received_bytes: 2048,
            total_bytes: 2048,
            updated_at: 1700000000000,
        };
        let dl_raw = serde_json::to_string(&dl).unwrap();
        assert!(dl_raw.contains(r#""receivedBytes":2048"#));
        let dl_back: BrowserDownload = serde_json::from_str(&dl_raw).unwrap();
        assert_eq!(dl_back, dl);

        let bm = BrowserBookmark {
            id: "bm-1".into(),
            kind: "bookmark".into(),
            title: "Docs".into(),
            url: "https://example.com/docs".into(),
            parent_id: Some("bm-folder".into()),
            position: 2,
            created_at: 100,
            updated_at: 200,
        };
        let bm_raw = serde_json::to_string(&bm).unwrap();
        assert!(bm_raw.contains(r#""parentId":"bm-folder""#));
        let bm_back: BrowserBookmark = serde_json::from_str(&bm_raw).unwrap();
        assert_eq!(bm_back, bm);
    }

    #[test]
    fn delivery_and_rewound_roundtrip() {
        assert_eq!(SendDelivery::default(), SendDelivery::Auto);
        assert_eq!(serde_json::to_string(&SendDelivery::Queue).unwrap(), r#""queue""#);
        assert_eq!(serde_json::to_string(&SendDelivery::Steer).unwrap(), r#""steer""#);
        let ev = Event {
            seq: 12,
            ts: 99,
            body: EventBody::Rewound {
                to_seq: 5,
                turn: 2,
                files_restored: true,
                undo_ref: Some("refs/yi/checkpoints/s1/undo-123".into()),
            },
        };
        let raw = serde_json::to_string(&ev).unwrap();
        assert!(raw.contains(r#""kind":"rewound""#));
        assert!(raw.contains(r#""toSeq":5"#));
        assert!(raw.contains(r#""filesRestored":true"#));
        assert!(raw.contains(r#""undoRef":"refs/yi/checkpoints/s1/undo-123""#));
        let back: Event = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.body, ev.body);
    }

    #[test]
    fn agent_id_and_session_kind_validation() {
        assert_eq!(AgentId::try_new("claude").unwrap().as_str(), "claude");
        assert_eq!(AgentId::try_new("acp:copilot").unwrap().custom_acp_slug(), Some("copilot"));
        assert!(AgentId::try_new("acp:my_agent-2").unwrap().is_custom_acp());
        assert_eq!(AgentId::try_new("gemini-cli").unwrap().as_str(), "gemini-cli");

        // Reject invalid, empty, bare "acp", uppercase, and reserved non-AI session slugs.
        for bad in ["", "   ", "acp", "acp:", "acp:BadCase", "shell", "files", "browser", "Upper", "a/b", "a:b"] {
            assert!(AgentId::try_new(bad).is_err(), "expected invalid AgentId: {bad:?}");
            let json_str = serde_json::to_string(bad).unwrap();
            assert!(serde_json::from_str::<AgentId>(&json_str).is_err(), "serde must reject: {bad:?}");
        }

        // Legacy pair roundtrip.
        let copilot = AgentId::custom_acp("copilot").unwrap();
        assert_eq!(copilot.to_legacy_pair(), ("acp", Some("copilot")));
        assert_eq!(AgentId::from_legacy_pair("acp", Some("copilot")).unwrap(), copilot);
        assert!(AgentId::from_legacy_pair("acp", None).is_err());

        // SessionKind parsing and separation from non-AI kinds.
        assert_eq!(SessionKind::parse("shell", None).unwrap(), SessionKind::Shell);
        assert_eq!(SessionKind::parse("files", None).unwrap(), SessionKind::Files);
        assert_eq!(SessionKind::parse("browser", None).unwrap(), SessionKind::Browser);
        assert!(!SessionKind::Shell.is_agent());
        assert!(SessionKind::Shell.has_process());
        assert!(!SessionKind::Files.has_process());
        assert!(!SessionKind::Browser.has_process());

        let acp_kind = SessionKind::parse("acp", Some("copilot")).unwrap();
        assert_eq!(acp_kind, SessionKind::Agent(copilot.clone()));
        assert_eq!(acp_kind.as_str(), "acp:copilot");
        assert_eq!(acp_kind.to_legacy_pair(), ("acp", Some("copilot")));
        assert_eq!(serde_json::to_string(&acp_kind).unwrap(), r#""acp:copilot""#);
        assert_eq!(serde_json::from_str::<SessionKind>(r#""acp:copilot""#).unwrap(), acp_kind);
    }

    #[test]
    fn session_info_v1_v2_and_rollback_compat() {
        // 1. Deserialize pure v1 JSON (no "agent" field) for custom ACP session.
        let v1_json = serde_json::json!({
            "id": "s-1",
            "tool": "acp",
            "acpAgentId": "copilot",
            "acpAgentName": "GitHub Copilot",
            "mode": "structured",
            "cwd": "/repo",
            "title": "hello",
            "status": "idle",
            "externalId": "ext-1",
            "createdAt": 1,
            "updatedAt": 2,
            "lastSeq": 3,
            "pendingPermissions": 0,
            "usage": {}
        });
        let info: SessionInfo = serde_json::from_value(v1_json).unwrap();
        assert_eq!(info.tool, ToolKind::Acp);
        assert_eq!(info.acp_agent_id.as_deref(), Some("copilot"));
        assert_eq!(info.agent_id(), Some(AgentId::custom_acp("copilot").unwrap()));
        assert_eq!(info.session_kind_str(), "acp:copilot");

        // 2. Serialize emits BOTH v2 "agent" AND v1 rollback fields ("tool":"acp" + "acpAgentId":"copilot").
        let serialized = serde_json::to_value(&info).unwrap();
        assert_eq!(serialized["agent"], "acp:copilot");
        assert_eq!(serialized["tool"], "acp");
        assert_eq!(serialized["acpAgentId"], "copilot");

        // 3. Deserialize pure v2 JSON (ONLY "agent":"acp:copilot", no "tool" or "acpAgentId").
        let v2_only = serde_json::json!({
            "id": "s-2",
            "agent": "acp:copilot",
            "mode": "structured",
            "cwd": "/repo",
            "title": "v2",
            "status": "idle",
            "externalId": null,
            "createdAt": 1,
            "updatedAt": 2,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        });
        let info2: SessionInfo = serde_json::from_value(v2_only).unwrap();
        assert_eq!(info2.tool, ToolKind::Acp);
        assert_eq!(info2.acp_agent_id.as_deref(), Some("copilot"));
        assert_eq!(info2.session_kind().unwrap(), SessionKind::Agent(AgentId::custom_acp("copilot").unwrap()));
    }

    #[test]
    fn handoff_event_v1_v2_and_legacy_bare_acp_compat() {
        // v2 custom ACP handoff emits agent + legacy tool + acpAgentId.
        let ev = Event {
            seq: 5,
            ts: 100,
            body: EventBody::handoff("s-2", AgentId::custom_acp("copilot").unwrap(), true),
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["kind"], "handoff");
        assert_eq!(v["agent"], "acp:copilot");
        assert_eq!(v["tool"], "acp");
        assert_eq!(v["acpAgentId"], "copilot");
        assert_eq!(v["to"], true);
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back.body, ev.body);

        // Pure v2 JSON without "tool" deserializes cleanly.
        let v2_only = serde_json::json!({
            "seq": 6, "ts": 101, "kind": "handoff",
            "sessionId": "s-3", "agent": "codex", "to": false
        });
        let back2: Event = serde_json::from_value(v2_only).unwrap();
        assert_eq!(back2.body, EventBody::handoff("s-3", AgentId::builtin("codex"), false));

        // Legacy persisted bare "tool":"acp" (without acpAgentId) must remain readable!
        let legacy_bare_acp = serde_json::json!({
            "seq": 7, "ts": 102, "kind": "handoff",
            "sessionId": "s-4", "tool": "acp", "to": true
        });
        let back3: Event = serde_json::from_value(legacy_bare_acp).unwrap();
        match back3.body {
            EventBody::Handoff(h) => {
                assert_eq!(h.tool, ToolKind::Acp);
                assert!(h.agent.is_none());
                assert_eq!(h.agent_str(), "acp");
            }
            other => panic!("expected Handoff, got {other:?}"),
        }

        // Non-AI legacy ToolKind variants (shell/files/browser) must serialize without "agent"
        // and roundtrip cleanly, including reading payloads that carry non-AI slugs in "agent".
        for tk in [ToolKind::Shell, ToolKind::Files, ToolKind::Browser] {
            let non_ai = Event {
                seq: 8,
                ts: 103,
                body: EventBody::handoff_legacy("s-non-ai", tk, None, true),
            };
            let v = serde_json::to_value(&non_ai).unwrap();
            assert!(v.get("agent").is_none(), "non-AI handoff must omit agent field for {tk:?}: {v}");
            assert_eq!(v["tool"], tk.as_str());
            let rt: Event = serde_json::from_value(v).unwrap();
            assert_eq!(rt.body, non_ai.body);

            let with_agent_key = serde_json::json!({
                "seq": 9, "ts": 104, "kind": "handoff",
                "sessionId": "s-non-ai", "agent": tk.as_str(), "tool": tk.as_str(), "to": false
            });
            let rt2: Event = serde_json::from_value(with_agent_key).unwrap();
            assert_eq!(rt2.body, EventBody::handoff_legacy("s-non-ai", tk, None, false));
        }

        // Invalid agent strings must still be rejected.
        let invalid = serde_json::json!({
            "seq": 10, "ts": 105, "kind": "handoff",
            "sessionId": "s-bad", "agent": "BAD!ID", "to": true
        });
        assert!(serde_json::from_value::<Event>(invalid).is_err());
    }

    #[test]
    fn event_body_kind_str_matches_serde_tag() {
        let samples = vec![
            EventBody::UserMessage { text: "hi".into(), images: vec![], origin: None },
            EventBody::AssistantText { id: "a".into(), text: "ok".into() },
            EventBody::AsyncQuestion { id: "q".into(), questions: vec![] },
            EventBody::assistant_delta("a", "d"),
            EventBody::Thinking { id: "t".into(), text: "hmm".into() },
            EventBody::thinking_delta("t", "d"),
            EventBody::ComputerUse { action_id: "1".into(), tool: "click".into(), status: "ok".into(), message: "".into(), duration_ms: 1, images: vec![] },
            EventBody::BrowserUse { action_id: "1".into(), tool: "open".into(), status: "ok".into(), message: "".into(), duration_ms: 1, url: "".into(), images: vec![] },
            EventBody::Memory { action: "saved".into(), scope: MemoryScope::Global, project_key: None, project_name: None, id: "m".into(), title: "t".into(), description: "".into(), mode: MemoryMode::OnDemand, undo_id: None, pending_id: None },
            EventBody::ConsoleAction { confirm_id: "c".into(), status: "pending".into(), domain: "d".into(), action: "a".into(), summary: "s".into(), args: Value::Null, result_summary: None, result_detail: None },
            EventBody::ToolCall { id: "1".into(), name: "Bash".into(), title: "ls".into(), input: Value::Null, diffs: vec![] },
            EventBody::ToolResult { id: "1".into(), output: "ok".into(), is_error: false },
            EventBody::PermissionRequest { request_id: "r".into(), tool_name: "Bash".into(), title: "ls".into(), title_detail: None, input: Value::Null, options: vec![], questions: vec![] },
            EventBody::PermissionResolved { request_id: "r".into(), option_id: "allow".into(), answers: vec![] },
            EventBody::Plan { entries: vec![], session_scoped: false },
            EventBody::Status { status: SessionStatus::Idle, message: None, detail: None },
            EventBody::TurnEnd { stop_reason: None, model: None },
            EventBody::Usage { usage: Usage::default() },
            EventBody::error("boom"),
            EventBody::system("note"),
            EventBody::Compact { phase: "done".into(), trigger: None, pre_tokens: None, post_tokens: None, duration_ms: None },
            EventBody::RateLimit { phase: "hit".into(), resets_at: None, limit: None, resume_at: None, reason: None },
            EventBody::Interrupted { reason: "restart".into() },
            EventBody::handoff("s1", AgentId::builtin("claude"), true),
            EventBody::Cleared {},
            EventBody::Rewound { to_seq: 1, turn: 1, files_restored: false, undo_ref: None },
            EventBody::AccountSwitched { from_id: None, from_label: None, to_id: "a".into(), to_label: "A".into(), reason: "manual".into(), context_carried: "fresh".into() },
            EventBody::ConnectorOffer { offer_id: "o".into(), bot_id: "b".into(), app: "feishu".into(), manifest_id: None, title: None, reason: None },
            EventBody::BotMemoryReceipt { bot_id: "b".into(), action: "saved".into(), summary: "s".into(), undo_id: None, added: None, removed: None, merged: None, archived: None },
            EventBody::BotInteraction {
                interaction_id: "i".into(), bot_id: "b".into(), task_id: None, interaction_kind: "reply".into(),
                state: "pending".into(), title: "t".into(), summary: "s".into(), details: None, draft_text: None,
                meta: None, options: vec![], allow_edit: false, allow_always: false, created_at: None,
                expires_at: None, decision: None, option_id: None, edited_text: None, comment: None,
                resolved_by: None, result: None, resolved_at: None,
            },
        ];
        assert_eq!(samples.len(), 30);
        for body in samples {
            let v = serde_json::to_value(&body).unwrap();
            assert_eq!(v["kind"].as_str(), Some(body.kind_str()));
        }
    }

    #[test]
    fn settings_mcp_and_method_compat_helpers() {
        let mut settings = DaemonSettings::default();
        settings.tools.insert("claude".into(), ToolOverride { command: "/old/claude".into(), extra_args: vec![] });
        settings.agents.insert("claude".into(), AgentOverride { command: "/new/claude".into(), extra_args: vec!["--v".into()] });
        settings.tools.insert("codex".into(), ToolOverride { command: "/usr/bin/codex".into(), extra_args: vec![] });
        assert_eq!(settings.effective_agent_override("claude").unwrap().command, "/new/claude");
        assert_eq!(settings.effective_agent_override("codex").unwrap().command, "/usr/bin/codex");
        settings.sync_agent_tool_mirrors();
        assert_eq!(settings.tools["claude"].command, "/new/claude");
        assert_eq!(settings.agents["codex"].command, "/usr/bin/codex");

        let mcp: McpServerConfig = serde_json::from_value(serde_json::json!({
            "name": "srv", "command": "x", "tools": ["acp"]
        }))
        .unwrap();
        assert!(mcp.matches_agent(&AgentId::custom_acp("copilot").unwrap()));
        assert!(!mcp.matches_agent(&AgentId::builtin("claude")));

        assert_eq!(methods::canonical_agent_method(methods::TOOLS_MODELS), methods::AGENTS_MODELS);
        assert_eq!(methods::canonical_agent_method(methods::ACP_TEST), methods::AGENTS_CUSTOM_TEST);
        assert_eq!(methods::AGENTS_COMMANDS, "agents.commands");
        assert!(!methods::is_bot_rpc(methods::AGENTS_COMMANDS));
        assert!(!methods::is_agent_account_rpc(methods::AGENTS_COMMANDS));
        assert!(methods::is_agent_account_rpc(methods::AGENTS_ACCOUNTS_REVEAL));
        assert!(methods::is_agent_account_rpc(methods::TOOLS_ACCOUNTS_REVEAL));
        assert_eq!(methods::notification_for_protocol(methods::EV_AGENTS_UPDATING, 2), methods::EV_AGENTS_UPDATING);
        assert_eq!(methods::notification_for_protocol(methods::EV_AGENTS_UPDATING, 1), methods::EV_TOOLS_UPDATING);
        assert_eq!(methods::notification_for_protocol(methods::EV_AGENTS_UPDATED, 1), methods::EV_ACP_AGENTS_UPDATED);
    }

    #[test]
    fn open_builtin_agent_and_custom_acp_roundtrip_without_proto_enum_change() {
        // 1. A future built-in agent ("gemini-cli") not present in ToolKind must round-trip cleanly
        // through SessionInfo and all agent-scoped wire structs without deserialization failure or
        // being mislabeled as "acp".
        let session_v2 = serde_json::json!({
            "id": "s-gemini",
            "agent": "gemini-cli",
            "mode": "structured",
            "cwd": "/repo",
            "title": "Gemini",
            "status": "idle",
            "externalId": null,
            "createdAt": 1,
            "updatedAt": 2,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        });
        let s: SessionInfo = serde_json::from_value(session_v2).unwrap();
        assert_eq!(s.agent_id().unwrap().as_str(), "gemini-cli");
        assert_eq!(s.session_kind_str(), "gemini-cli");
        let s_out = serde_json::to_value(&s).unwrap();
        assert_eq!(s_out["agent"], "gemini-cli");
        assert_eq!(s_out["tool"], "gemini-cli");
        assert!(s_out.get("acpAgentId").is_none());

        // 2. Custom ACP ("acp:copilot") must preserve its slug across structs lacking acp_agent_id.
        let hist_in = serde_json::json!({
            "agent": "acp:copilot",
            "id": "ext-1",
            "cwd": "/repo",
            "title": "Copilot run",
            "updatedAt": 100,
            "readable": false
        });
        let he: HistoryEntry = serde_json::from_value(hist_in).unwrap();
        assert_eq!(he.agent_id().unwrap().as_str(), "acp:copilot");
        let he_out = serde_json::to_value(&he).unwrap();
        assert_eq!(he_out["agent"], "acp:copilot");
        assert_eq!(he_out["tool"], "acp");
        assert_eq!(he_out["acpAgentId"], "copilot");

        let hi: HistoryImportItem = serde_json::from_value(serde_json::json!({
            "agent": "acp:copilot",
            "id": "ext-1",
            "cwd": "/repo"
        }))
        .unwrap();
        assert_eq!(hi.agent_id().unwrap().as_str(), "acp:copilot");
        let hi_out = serde_json::to_value(&hi).unwrap();
        assert_eq!(hi_out["agent"], "acp:copilot");
        assert_eq!(hi_out["acpAgentId"], "copilot");

        let te: TaskEventsResponse = serde_json::from_value(serde_json::json!({
            "taskId": "t-1",
            "agent": "gemini-cli",
            "status": "completed",
            "events": []
        }))
        .unwrap();
        assert_eq!(te.agent_id().unwrap().as_str(), "gemini-cli");
        let te_out = serde_json::to_value(&te).unwrap();
        assert_eq!(te_out["agent"], "gemini-cli");
        assert_eq!(te_out["tool"], "gemini-cli");

        let acc: AccountProfileView = serde_json::from_value(serde_json::json!({
            "id": "a1",
            "agent": "gemini-cli",
            "label": "Work",
            "authKind": "oauth",
            "isolation": "isolated",
            "active": true,
            "allowAutoFailover": true,
            "priority": 0
        }))
        .unwrap();
        assert_eq!(acc.agent_id().unwrap().as_str(), "gemini-cli");
        assert_eq!(serde_json::to_value(&acc).unwrap()["agent"], "gemini-cli");

        let sum: ToolAccountsSummary = serde_json::from_value(serde_json::json!({
            "agent": "gemini-cli",
            "oauthIsolation": "isolated",
            "supportsOauth": true,
            "supportsApiKey": false,
            "supportsDeviceAuth": false,
            "supportsInteractiveLogin": false,
            "autoFailover": true,
            "accounts": []
        }))
        .unwrap();
        assert_eq!(sum.agent_id().unwrap().as_str(), "gemini-cli");
        assert_eq!(serde_json::to_value(&sum).unwrap()["agent"], "gemini-cli");

        // 3. Non-AI SessionKind ("shell") still has agent: None and serializes cleanly.
        let sh: SessionInfo = serde_json::from_value(serde_json::json!({
            "id": "s-sh",
            "tool": "shell",
            "mode": "terminal",
            "cwd": "/repo",
            "title": "Shell",
            "status": "idle",
            "externalId": null,
            "createdAt": 1,
            "updatedAt": 2,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        }))
        .unwrap();
        assert!(sh.agent.is_none());
        assert_eq!(sh.session_kind().unwrap(), SessionKind::Shell);
        let sh_out = serde_json::to_value(&sh).unwrap();
        assert_eq!(sh_out["agent"], "shell");
        assert_eq!(sh_out["tool"], "shell");
    }

    #[test]
    fn legacy_bare_acp_session_without_slug_roundtrips_without_breaking_reload() {
        let legacy_json = serde_json::json!({
            "id": "s-legacy-acp",
            "tool": "acp",
            "mode": "structured",
            "cwd": "/repo",
            "title": "Old ACP",
            "status": "idle",
            "externalId": null,
            "createdAt": 1,
            "updatedAt": 2,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        });
        let info: SessionInfo = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(info.tool, ToolKind::Acp);
        assert!(info.agent.is_none());
        assert!(info.acp_agent_id.is_none());

        let saved = serde_json::to_value(&info).unwrap();
        assert_eq!(saved["tool"], "acp");
        assert!(saved.get("agent").is_none(), "bare acp without slug must omit invalid agent field: {saved}");

        // Reloading the re-saved JSON must succeed cleanly (never dropped by load_sessions)
        let reloaded: SessionInfo = serde_json::from_value(saved).unwrap();
        assert_eq!(reloaded.id, "s-legacy-acp");
        assert_eq!(reloaded.tool, ToolKind::Acp);
        assert!(reloaded.agent.is_none());
    }

    #[test]
    fn mcp_server_matches_agent_respects_authoritative_agents_and_acp_wildcard() {
        let claude = AgentId::builtin("claude");
        let codex = AgentId::builtin("codex");
        let custom = AgentId::custom_acp("copilot").unwrap();

        // Explicit `agents` must NOT union stale built-ins left in `tools`
        let srv_explicit = McpServerConfig {
            agents: vec![codex.clone()],
            tools: vec![ToolKind::Claude],
            ..Default::default()
        };
        assert!(srv_explicit.matches_agent(&codex));
        assert!(!srv_explicit.matches_agent(&claude));
        assert!(!srv_explicit.matches_agent(&custom));

        // Explicit `agents` still honors legacy `ToolKind::Acp` wildcard in `tools`
        let srv_with_wildcard = McpServerConfig {
            agents: vec![codex.clone()],
            tools: vec![ToolKind::Codex, ToolKind::Acp],
            ..Default::default()
        };
        assert!(srv_with_wildcard.matches_agent(&codex));
        assert!(srv_with_wildcard.matches_agent(&custom));
        assert!(!srv_with_wildcard.matches_agent(&claude));

        // Wildcard-only `tools: ["acp"]` with empty `agents` must NEVER widen to all agents
        let srv_wildcard_only = McpServerConfig {
            agents: vec![],
            tools: vec![ToolKind::Acp],
            ..Default::default()
        };
        assert!(srv_wildcard_only.matches_agent(&custom));
        assert!(!srv_wildcard_only.matches_agent(&claude));
        assert!(!srv_wildcard_only.matches_agent(&codex));

        // Both empty => matches all AI agents
        let srv_all = McpServerConfig::default();
        assert!(srv_all.matches_agent(&claude));
        assert!(srv_all.matches_agent(&codex));
        assert!(srv_all.matches_agent(&custom));

        // Reconciling a tools-only edit (e.g. Claude -> Codex) overwrites stale `agents`
        let old = McpServerConfig {
            agents: vec![claude.clone()],
            tools: vec![ToolKind::Claude],
            ..Default::default()
        };
        let mut edited_tools_only = McpServerConfig {
            agents: vec![claude.clone()],
            tools: vec![ToolKind::Codex],
            ..Default::default()
        };
        edited_tools_only.reconcile_selection(Some(&old), true, true);
        assert_eq!(edited_tools_only.agents, vec![codex.clone()]);
        assert_eq!(edited_tools_only.tools, vec![ToolKind::Codex]);
        assert!(edited_tools_only.matches_agent(&codex));
        assert!(!edited_tools_only.matches_agent(&claude));
    }

    #[test]
    fn mcp_server_specific_custom_acp_never_widens_to_all_acp() {
        let claude = AgentId::builtin("claude");
        let foo = AgentId::custom_acp("foo").unwrap();
        let bar = AgentId::custom_acp("bar").unwrap();

        // Agents-only submission with a single custom ACP agent must NOT emit legacy `ToolKind::Acp`.
        let mut srv = McpServerConfig {
            agents: vec![foo.clone()],
            tools: vec![],
            ..Default::default()
        };
        srv.reconcile_selection(None, true, false);
        assert_eq!(srv.agents, vec![foo.clone()]);
        assert!(srv.tools.is_empty(), "specific acp:foo must not synthesize ToolKind::Acp");
        assert!(srv.matches_agent(&foo));
        assert!(!srv.matches_agent(&bar));
        assert!(!srv.matches_agent(&claude));

        // Dual-field submission with built-in + specific custom ACP keeps only built-in in `tools`.
        let mut mixed = McpServerConfig {
            agents: vec![claude.clone(), foo.clone()],
            tools: vec![ToolKind::Claude],
            ..Default::default()
        };
        mixed.reconcile_selection(None, true, true);
        assert_eq!(mixed.agents, vec![claude.clone(), foo.clone()]);
        assert_eq!(mixed.tools, vec![ToolKind::Claude]);
        assert!(mixed.matches_agent(&claude));
        assert!(mixed.matches_agent(&foo));
        assert!(!mixed.matches_agent(&bar));

        // Toggling explicit all-ACP wildcard on/off alongside a specific custom ACP preserves `agents`.
        let old_specific = srv.clone();
        let mut add_wildcard = McpServerConfig {
            agents: vec![foo.clone()],
            tools: vec![ToolKind::Acp],
            ..Default::default()
        };
        add_wildcard.reconcile_selection(Some(&old_specific), true, true);
        assert_eq!(add_wildcard.agents, vec![foo.clone()]);
        assert_eq!(add_wildcard.tools, vec![ToolKind::Acp]);
        assert!(add_wildcard.matches_agent(&foo));
        assert!(add_wildcard.matches_agent(&bar));

        let mut drop_wildcard = McpServerConfig {
            agents: vec![foo.clone()],
            tools: vec![],
            ..Default::default()
        };
        drop_wildcard.reconcile_selection(Some(&add_wildcard), true, true);
        assert_eq!(drop_wildcard.agents, vec![foo.clone()]);
        assert!(drop_wildcard.tools.is_empty());
        assert!(drop_wildcard.matches_agent(&foo));
        assert!(!drop_wildcard.matches_agent(&bar));
    }

    #[test]
    fn session_info_ai_dispatched_serde_and_suppression_matrix() {
        let legacy_json = serde_json::json!({
            "id": "s-legacy",
            "tool": "claude",
            "mode": "structured",
            "cwd": "/tmp",
            "title": "Legacy",
            "status": "idle",
            "externalId": null,
            "createdAt": 1,
            "updatedAt": 2,
            "lastSeq": 1,
            "pendingPermissions": 0,
            "usage": {}
        });
        let mut info: SessionInfo = serde_json::from_value(legacy_json).unwrap();
        assert!(!info.ai_dispatched);
        assert!(!info.user_taken_over);
        assert!(!info.is_ai_dispatched_source());
        assert!(!info.suppresses_completion_notice());

        // False flags are omitted from wire JSON for backward compatibility.
        let wire = serde_json::to_value(&info).unwrap();
        assert!(wire.get("aiDispatched").is_none());
        assert!(wire.get("userTakenOver").is_none());

        // 1) Explicit ai_dispatched = true
        info.ai_dispatched = true;
        assert!(info.is_ai_dispatched_source());
        assert!(info.suppresses_completion_notice());
        let wire_ai = serde_json::to_value(&info).unwrap();
        assert_eq!(wire_ai["aiDispatched"], serde_json::json!(true));
        assert!(wire_ai.get("userTakenOver").is_none());

        info.user_taken_over = true;
        assert!(info.is_ai_dispatched_source());
        assert!(!info.suppresses_completion_notice());
        let wire_taken = serde_json::to_value(&info).unwrap();
        assert_eq!(wire_taken["userTakenOver"], serde_json::json!(true));
        let roundtrip: SessionInfo = serde_json::from_value(wire_taken).unwrap();
        assert!(roundtrip.ai_dispatched);
        assert!(roundtrip.user_taken_over);

        // 2) Pre-upgrade collab worker (ai_dispatched == false, collab == Some)
        info.ai_dispatched = false;
        info.user_taken_over = false;
        info.collab = Some(CollabWorkerMeta {
            run_id: "r1".into(),
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            attempt_no: 1,
            coordinator_principal_id: "sess:p1".into(),
            read_only: false,
            read_scope: CollabReadScope::None,
            snapshot_commit: None,
        });
        assert!(info.is_ai_dispatched_source());
        assert!(info.suppresses_completion_notice());
        info.user_taken_over = true;
        assert!(!info.suppresses_completion_notice());

        // 3) Bot task vs Bot main session
        info.collab = None;
        info.user_taken_over = false;
        info.bot = Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Bot".into(),
            role: "task".into(),
            task_id: Some("task-1".into()),
            client_id: String::new(),
        });
        assert!(info.is_ai_dispatched_source());
        assert!(info.suppresses_completion_notice());
        info.user_taken_over = true;
        assert!(!info.suppresses_completion_notice());

        info.user_taken_over = false;
        info.bot = Some(BotLink {
            bot_id: "b1".into(),
            bot_name: "Bot".into(),
            role: "bot".into(),
            task_id: None,
            client_id: String::new(),
        });
        assert!(!info.is_ai_dispatched_source());
        assert!(!info.suppresses_completion_notice());
    }
}
