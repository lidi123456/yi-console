//! Hub: the session manager. Holds the runtime state of every session and handles event numbering, persistence and broadcasting.

mod browser_sessions;
pub(crate) mod deliver;
mod emit;
mod failover;
pub(crate) mod models;
mod restore;
mod rewind;
mod search_stats;
mod session_ops;
pub(crate) mod terminal;
mod worktree;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod chaos_tests;

pub use emit::Emitter;
pub use search_stats::AgentCommandsQuery;
pub use worktree::{EnterWorktreeOutcome, RenameSessionMetaOpts, RenameWorktreeOpts};
pub(crate) use deliver::{leading_slash_token, strip_handoff_prefix};
pub(crate) use terminal::RunRef;
#[cfg(test)]
pub(crate) use terminal::{match_runs_by_pid_lock, match_runs_by_start_window};

use crate::adapters::{self, AdapterCmd, Prompt, PromptImage, StartSpec};
use crate::store::Store;
use crate::util::{now_ms, truncate};
use anyhow::{anyhow, bail, Result};
use browser_sessions::{normalize_browser_color, url_host_label};
use models::{base_model, models_path, SessionModels};
use search_stats::{command_cache_key, session_command_agent_key, spec_command_agent_key, CommandFlights};
#[cfg(test)]
use session_ops::{after_users, count_users};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use terminal::{norm_cwd, start_when_sized};
use tokio::sync::{broadcast, mpsc, watch};
use worktree::plan_session_worktree_naming;
use yi_proto::*;

/// Terminal replay buffer limit
const TERM_BUF_MAX: usize = 2 * 1024 * 1024;

/// Per-stream in-memory sliding-window cap for unfinalized assistant text / thinking (512 KiB each)
pub(super) const LIVE_STREAM_MAX_BYTES: usize = 512 * 1024;

/// Matches a finalized `AssistantText` / `Thinking` id against a live streaming segment id
/// (handles exact matches and Claude's `<msg_id>:<block_index>` suffixed finalized ids).
pub(super) fn live_id_matches(live_id: &str, final_id: &str) -> bool {
    final_id == live_id
        || (final_id.len() > live_id.len()
            && final_id.starts_with(live_id)
            && final_id.as_bytes()[live_id.len()] == b':')
}

/// Normalize a workspace directory path consistently with frontend `normDirKey`
/// (`\` -> `/`, trailing `/` stripped except bare `/`, Windows drive paths lowercased with full Unicode semantics).
pub(crate) fn norm_dir_key(p: &str) -> String {
    let replaced = p.trim().replace('\\', "/");
    let trimmed = replaced.trim_end_matches('/');
    let base = if trimmed.is_empty() && replaced.starts_with('/') {
        "/"
    } else {
        trimmed
    };
    let bytes = base.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        base.to_lowercase()
    } else {
        base.to_string()
    }
}

/// Canonical project directory key for grouping a host session (resolves managed worktrees back to `repo_root`).
pub(crate) fn session_project_dir_key(info: &SessionInfo) -> String {
    let raw = info
        .worktree
        .as_ref()
        .map(|w| w.repo_root.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(info.cwd.as_str());
    norm_dir_key(raw)
}

/// Bounded in-memory tail sliding-window buffer for one live stream kind (assistant text or thinking).
#[derive(Debug, Default)]
pub(super) struct LiveBuffer {
    pub(super) segments: Vec<LiveStreamSegment>,
    total_bytes: usize,
}

impl LiveBuffer {
    pub(super) fn push(&mut self, id: &str, delta: &str, ts: i64, after_seq: i64, max_bytes: usize) -> (u64, i64) {
        let idx = if let Some(i) = self.segments.iter().position(|s| s.id == id) {
            i
        } else {
            self.segments.push(LiveStreamSegment {
                id: id.to_string(),
                text: String::new(),
                seq: 0,
                after_seq,
                started_at: ts,
                truncated: false,
            });
            self.segments.len() - 1
        };
        let seg = &mut self.segments[idx];
        seg.seq += 1;
        let seq = seg.seq;
        let seg_after_seq = seg.after_seq;
        seg.text.push_str(delta);
        self.total_bytes += delta.len();

        while self.total_bytes > max_bytes && !self.segments.is_empty() {
            let excess = self.total_bytes - max_bytes;
            if self.segments.len() > 1 && self.segments[0].text.len() <= excess {
                let dropped = self.segments.remove(0);
                self.total_bytes -= dropped.text.len();
                self.segments[0].truncated = true;
            } else {
                let first = &mut self.segments[0];
                let mut cut = excess.min(first.text.len());
                while cut < first.text.len() && !first.text.is_char_boundary(cut) {
                    cut += 1;
                }
                first.text.drain(..cut);
                first.truncated = true;
                self.total_bytes -= cut;
                break;
            }
        }
        (seq, seg_after_seq)
    }

    pub(super) fn remove_matching(&mut self, final_id: &str) {
        self.segments.retain(|s| !live_id_matches(&s.id, final_id));
        self.total_bytes = self.segments.iter().map(|s| s.text.len()).sum();
    }

    pub(super) fn remove_exact(&mut self, id: &str) {
        self.segments.retain(|s| s.id != id);
        self.total_bytes = self.segments.iter().map(|s| s.text.len()).sum();
    }

    pub(super) fn clear_other_ids(&mut self, keep_id: &str) {
        if self.segments.iter().any(|s| s.id != keep_id) {
            self.segments.retain(|s| s.id == keep_id);
            self.total_bytes = self.segments.iter().map(|s| s.text.len()).sum();
        }
    }

    pub(super) fn clear(&mut self) {
        self.segments.clear();
        self.total_bytes = 0;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    pub(super) fn snapshot(&self) -> Vec<LiveStreamSegment> {
        self.segments.clone()
    }
}

#[derive(Debug, Clone)]
pub(super) struct SealedSegment {
    /// Cumulative exact sealed prefix when `!truncated`, or the latest continuous tail anchor
    /// capped to `LIVE_STREAM_MAX_BYTES` when `truncated == true` (never contains a mid-gap).
    pub(super) text: String,
    /// True once any sealed slice was truncated or the cumulative sealed length exceeded `LIVE_STREAM_MAX_BYTES`.
    pub(super) truncated: bool,
    /// Number of persisted mid-turn seals emitted for this segment id (used for unique `:sealN` suffixes).
    /// Remains 0 if only whitespace-only bytes were recorded for prefix continuity without emitting an event.
    pub(super) seal_count: u32,
}

/// Per-image size limit
pub const IMAGE_MAX: usize = 5 * 1024 * 1024;

/// Image sent by the client (base64)
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingImage {
    pub mime_type: String,
    pub data: String,
}

fn image_ext(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn uploads_dir(sid: &str) -> PathBuf {
    crate::paths::base_dir().join("uploads").join(sid)
}

/// Session ids are UUIDs we generate: only hex digits and `-`. Used before building paths to block `..`, absolute paths and empty strings
fn safe_sid(sid: &str) -> bool {
    !sid.is_empty() && sid.len() <= 64 && sid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Validate a session ID before using it as a ticket filename component (allows UUIDs and test IDs, blocks path traversal).
pub(crate) fn is_safe_ticket_sid(sid: &str) -> bool {
    !sid.is_empty()
        && sid.len() <= 64
        && sid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Regular files pasted / dropped into the input box: saved to `uploads/<session>/files/`, with (1) (2) appended on name clashes, deleted with the session
pub fn attach_file(sid: &str, name: &str, data: &str) -> Result<serde_json::Value> {
    let clean: String = std::path::Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
        .chars()
        // Replace spaces too: paths with spaces in @references need quoting, which some tools don't understand
        .map(|c| if c.is_control() || c.is_whitespace() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .collect();
    let clean = if clean.trim().is_empty() || clean.trim_matches('.').is_empty() { "file".to_string() } else { clean };
    let dir = uploads_dir(sid).join("files");
    std::fs::create_dir_all(&dir)?;
    let (stem, ext) = match clean.rfind('.') {
        Some(i) if i > 0 => (clean[..i].to_string(), clean[i..].to_string()),
        _ => (clean.clone(), String::new()),
    };
    let mut p = dir.join(&clean);
    let mut n = 1;
    while p.exists() {
        p = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    crate::fsapi::upload(&p.display().to_string(), data, false)
}

/// Subsequent chunks of a chunked upload: appended to the file `attach_file` just created. Only regular files already in this session's upload directory are accepted, up to 50MB total
pub fn attach_append(sid: &str, path: &str, data: &str) -> Result<serde_json::Value> {
    attach_append_in_dir(&uploads_dir(sid).join("files"), path, data)
}

fn attach_append_in_dir(files_dir: &Path, path: &str, data: &str) -> Result<serde_json::Value> {
    use base64::Engine;
    use std::io::Write;
    let p = PathBuf::from(path);
    if p.parent() != Some(files_dir) {
        return Err(AppError::forbidden(
            "session.attachWrongDir",
            "Can only append to this session's upload directory",
        )
        .into());
    }
    let meta = match std::fs::symlink_metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "session.uploadFileMissing",
                "Uploaded file not found (it may have been cancelled)",
            )
            .into());
        }
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(AppError::forbidden(
            "session.attachWrongDir",
            "Can only append to regular files in this session's upload directory",
        )
        .into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .map_err(|_| AppError::coded(error_codes::INVALID_PARAMS, "session.invalidFileData", "Invalid file data"))?;
    let len = meta.len();
    if len.saturating_add(bytes.len() as u64) > crate::fsapi::MAX_RAW {
        return Err(AppError::coded(error_codes::INVALID_PARAMS, "session.fileTooLarge50MB", "File exceeds 50MB limit").into());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(&p).map_err(|e| -> anyhow::Error {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return AppError::forbidden(
                "session.attachWrongDir",
                "Can only append to regular files in this session's upload directory",
            )
            .into();
        }
        e.into()
    })?;
    let open_meta = file.metadata()?;
    if !open_meta.file_type().is_file() {
        return Err(AppError::forbidden(
            "session.attachWrongDir",
            "Can only append to regular files in this session's upload directory",
        )
        .into());
    }
    let actual_len = open_meta.len();
    if actual_len.saturating_add(bytes.len() as u64) > crate::fsapi::MAX_RAW {
        return Err(AppError::coded(error_codes::INVALID_PARAMS, "session.fileTooLarge50MB", "File exceeds 50MB limit").into());
    }
    file.write_all(&bytes)?;
    Ok(json!({ "path": path, "size": actual_len + bytes.len() as u64 }))
}

/// Message to client connections. When `session_id` is set, it goes only to connections subscribed to that session.
#[derive(Debug, Clone)]
pub struct Outbound {
    pub session_id: Option<String>,
    pub method: &'static str,
    pub params: Value,
}

/// Process-lifetime runtime state for a session's current/recent adapter process.
/// Must remain a leaf lock below `info` and never be held together with `turn` or across `info`/`store`/`emit`.
struct ProcessRt {
    cmd: Option<mpsc::UnboundedSender<AdapterCmd>>,
    /// Incremented on every adapter start; late events from an old adapter are dropped by generation
    generation: u64,
    /// Permission mode when the current process started
    launched_mode: String,
    /// The account the current process's environment was built from (`StartSpec.account_id`; `None` = the system
    /// login): what that process's reports belong to
    launched_account: Option<String>,
    mcp_fingerprint: String,
    /// Models the tool reported on this start
    models: SessionModels,
    /// Slash commands reported by the tool
    commands: Vec<SlashCommand>,
    /// Cache key `(tool, cwd, account_id)` matching `commands` so account or cwd shifts never leak stale entries
    commands_key: Option<String>,
    /// Terminal-mode process runs (memory only), for matching the tool session each run created (`guess_terminal_session`)
    runs: Vec<TermRun>,
    /// Last terminal viewport dimensions reported via `pty.resize`
    term_size: Option<(u16, u16)>,
    /// The appended system prompt changed: ACP tools get it again with the next launch's first prompt
    prompt_dirty: bool,
    /// A new Client MCP server with instructions was attached on a resumed session: force re-sending client MCP notice on next launch
    client_mcp_notice_dirty: bool,
    /// Permission mode changed but needs a process restart to apply (Claude switching to allow-all); restart once this turn ends
    restart_pending: bool,
}

impl ProcessRt {
    fn new() -> Self {
        Self {
            cmd: None,
            generation: 0,
            launched_mode: String::new(),
            launched_account: None,
            mcp_fingerprint: mcp_fingerprint(&[], false),
            models: SessionModels::default(),
            commands: vec![],
            commands_key: None,
            runs: vec![],
            term_size: None,
            prompt_dirty: false,
            client_mcp_notice_dirty: false,
            restart_pending: false,
        }
    }

    fn clear_commands(&mut self) {
        self.commands.clear();
        self.commands_key = None;
    }

    fn running_tx(&self) -> Option<mpsc::UnboundedSender<AdapterCmd>> {
        self.cmd.as_ref().filter(|t| !t.is_closed()).cloned()
    }

    /// Take any command channel and bump `generation` if one was present so late exit events are ignored.
    fn retire_cmd(&mut self) -> Option<mpsc::UnboundedSender<AdapterCmd>> {
        let tx = self.cmd.take();
        if tx.is_some() {
            self.generation += 1;
        }
        self.clear_commands();
        tx
    }

    /// Clear `cmd` only when `gen` still owns the process slot so a late exiting generation
    /// never clobbers a newly launched replacement process.
    pub(super) fn clear_cmd_for_generation(&mut self, gen: u64) -> bool {
        if self.generation == gen {
            self.cmd = None;
            true
        } else {
            false
        }
    }

    /// Take any command channel and unconditionally bump `generation` so in-flight events/timers are retired.
    fn invalidate(&mut self) -> Option<mpsc::UnboundedSender<AdapterCmd>> {
        let tx = self.cmd.take();
        self.generation += 1;
        self.clear_commands();
        tx
    }

    fn reset(&mut self, kind: ResetKind) {
        let ProcessRt {
            cmd: _,
            generation: _,
            launched_mode: _,
            launched_account: _,
            mcp_fingerprint: _,
            models: _,
            commands,
            commands_key,
            runs: _,
            term_size: _,
            prompt_dirty: _,
            client_mcp_notice_dirty: _,
            restart_pending,
        } = self;
        *restart_pending = false;
        if matches!(kind, ResetKind::ModeSwitch) {
            commands.clear();
            *commands_key = None;
        }
    }
}

/// Deferred in-place worktree migration requested during an active turn (runs on TurnEnd once settled).
#[derive(Debug, Clone)]
struct PendingEnterWorktree {
    name: Option<String>,
    branch: Option<String>,
    base: Option<String>,
}

/// Turn- and handoff-lifetime runtime state for a session.
/// Must remain a leaf lock below `info` and never be held together with `proc` or across `info`/`store`/`emit`.
struct TurnRt {
    pending: HashSet<String>,
    /// Waiting approvals in arrival order; the first one is `info.pending`
    pending_briefs: Vec<PendingBrief>,
    /// Last reply segment of this turn; its beginning goes into the turn-finished notification
    last_text: String,
    /// In-progress streaming assistant deltas (sliding window up to 512 KiB), cleared once finalized or turn ends
    live_text: LiveBuffer,
    /// In-progress streaming thinking deltas (sliding window up to 512 KiB), cleared once finalized or superseded
    live_thinking: LiveBuffer,
    /// Sealed pre-steer assistant text prefixes awaiting final segment reconciliation
    sealed_text: HashMap<String, SealedSegment>,
    /// Sealed pre-steer thinking prefixes awaiting final segment reconciliation
    sealed_thinking: HashMap<String, SealedSegment>,
    /// Files edited in the current turn (`info.turn.files_changed` is its size)
    turn_files: HashSet<String>,
    /// Active turn's pre-turn hidden git checkpoint awaiting TurnEnd finalization
    active_checkpoint: Option<ActiveCheckpoint>,
    /// Side chat has not yet resolved its initial parent context (lazy resolution on first launch/delivery)
    side_context_pending: bool,
    /// The user clicked interrupt; don't auto-send queued messages after this turn
    interrupted: bool,
    /// Bumped whenever the pending automatic continue changes; a timer only fires while its token is still current
    resume_token: u64,
    /// This turn ended on the usage limit: hold queued messages and send a usage-limit notification instead of "turn finished"
    limited: bool,
    /// Asking the quota probe when the limit resets; the decision comes after the turn-end notification
    limit_probing: bool,
    /// Compact Level-2 handoff context queued for injection into the next delivered structured prompt
    pending_handoff: Option<String>,
    /// Queued automatic account failover `(target_account_id, resets_at, limit)` to run right after TurnEnd
    pending_failover: Option<(String, Option<i64>, Option<String>)>,
    /// Deferred in-place worktree migration scheduled to run right after TurnEnd once background tasks settle
    pending_enter_worktree: Option<PendingEnterWorktree>,
    /// Accounts already attempted during the current rate-limit streak (cleared on clean turn completion)
    failover_tried: Vec<String>,
    /// Last task snapshot read from an agent's native on-disk task directory
    native_plan: Option<(PathBuf, Vec<PlanEntry>)>,
    /// Monotonic checkpoint turn watermark preserved across trims
    next_checkpoint_turn: u32,
    /// Monotonic unique suffix for hidden git checkpoint refs
    next_checkpoint_ref: u64,
    /// Scoped path lists for recent rewind undo snapshots (`undo_ref -> only_paths`) so undo never overwrites sibling sessions
    undo_paths: HashMap<String, Option<Vec<String>>>,
    /// Active scheduled task ID when the currently running turn was triggered by `origin == "schedule"`.
    /// Cleared on turn end, interrupt, process exit, reset, or human message; used by `console_mcp`
    /// to prevent unattended scheduled turns from creating or mutating schedules (allowing only self-stop).
    active_schedule_id: Option<String>,
}

impl TurnRt {
    fn new(max_checkpoint_turn: u32) -> Self {
        Self {
            pending: HashSet::new(),
            pending_briefs: vec![],
            last_text: String::new(),
            live_text: LiveBuffer::default(),
            live_thinking: LiveBuffer::default(),
            sealed_text: HashMap::new(),
            sealed_thinking: HashMap::new(),
            turn_files: HashSet::new(),
            active_checkpoint: None,
            side_context_pending: false,
            interrupted: false,
            resume_token: 0,
            limited: false,
            limit_probing: false,
            pending_handoff: None,
            pending_failover: None,
            pending_enter_worktree: None,
            failover_tried: vec![],
            native_plan: None,
            next_checkpoint_turn: max_checkpoint_turn,
            next_checkpoint_ref: 0,
            undo_paths: HashMap::new(),
            active_schedule_id: None,
        }
    }

    fn reset(&mut self, kind: ResetKind) -> Option<String> {
        let TurnRt {
            pending,
            pending_briefs,
            last_text,
            live_text,
            live_thinking,
            sealed_text,
            sealed_thinking,
            turn_files,
            active_checkpoint,
            side_context_pending,
            interrupted,
            resume_token,
            limited,
            limit_probing,
            pending_handoff,
            pending_failover,
            pending_enter_worktree,
            failover_tried,
            native_plan,
            next_checkpoint_turn,
            next_checkpoint_ref: _,
            undo_paths,
            active_schedule_id,
        } = self;
        *active_schedule_id = None;
        *resume_token += 1;
        *limited = false;
        *limit_probing = false;
        pending.clear();
        pending_briefs.clear();
        turn_files.clear();
        last_text.clear();
        live_text.clear();
        live_thinking.clear();
        sealed_text.clear();
        sealed_thinking.clear();
        *interrupted = false;
        *native_plan = None;
        *pending_failover = None;
        *pending_enter_worktree = None;
        failover_tried.clear();
        let stale_ref = active_checkpoint.take().map(|c| c.base_ref);
        match kind {
            ResetKind::Clear => {
                *side_context_pending = false;
                *pending_handoff = None;
                *next_checkpoint_turn = 0;
                undo_paths.clear();
            }
            ResetKind::ModeSwitch => {}
        }
        stale_ref
    }
}

/// Maximum live events retained in memory per subagent (tail window)
pub(crate) const MAX_SUBAGENT_LIVE_EVENTS: usize = 500;

/// In-memory live/recent subagent record for `session.taskEvents` (never persisted to SQLite).
#[derive(Debug, Clone, Default)]
pub struct SubagentRecord {
    pub task_id: String,
    pub description: String,
    pub prompt: Option<String>,
    /// "running" | "completed" | "failed" | "stopped"
    pub status: String,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub tool_uses: Option<u64>,
    pub total_tokens: Option<u64>,
    pub output_file: Option<String>,
    pub source: Option<String>,
    pub aliases: Vec<String>,
    pub events: VecDeque<Event>,
    pub truncated: bool,
    pub next_seq: i64,
}

impl SubagentRecord {
    pub fn push_event(&mut self, ts: i64, body: EventBody) {
        self.next_seq += 1;
        if self.events.len() >= MAX_SUBAGENT_LIVE_EVENTS {
            self.events.pop_front();
            self.truncated = true;
        }
        self.events.push_back(Event {
            seq: self.next_seq,
            ts,
            body,
        });
    }
}

/// Per-session runtime state.
///
/// Strict lock hierarchy (never invert, never hold `proc` and `turn` together, never acquire `info`/`store`/`sessions`/`emit` under `proc` or `turn`):
/// `delivery_lock -> persist_lock -> queue / info -> proc | turn | activity_push | subagents`
pub(crate) struct SessionRt {
    pub(crate) info: Mutex<SessionInfo>,
    proc: Mutex<ProcessRt>,
    turn: Mutex<TurnRt>,
    /// Messages queued until the current turn ends
    queue: Mutex<VecDeque<Queued>>,
    term: Mutex<VecDeque<u8>>,
    /// Throttle for activity-only broadcasts: when the last one went out, and whether a trailing one is scheduled
    activity_push: Mutex<(i64, bool)>,
    /// In-memory live/recent subagent activity keyed by taskId (leaf lock, never persisted)
    subagents: Mutex<HashMap<String, SubagentRecord>>,
    /// Serializes message delivery / queue dispatch with in-place worktree migration
    delivery_lock: Mutex<()>,
    /// Serializes `SessionInfo` persistence and `session.updated` broadcasts with event commits and deletes
    persist_lock: Mutex<()>,
    /// An adapter watch (Antigravity's `AgyWatch`) is still waiting for background task discovery or a reactive wakeup turn
    watch_active: AtomicBool,
    /// Guards in-flight worktree migration against concurrent sends or duplicate enter_worktree calls
    worktree_busy: AtomicBool,
    /// Guards in-flight background semantic branch auto-rename so at most one runs per session
    worktree_auto_renaming: AtomicBool,
    /// True while `info.title` is still empty or auto-filled from the first user message (never manually/AI finalized)
    title_auto: AtomicBool,
    /// Ensures the one-shot MCP session title naming hint is only injected once per untitled session lifecycle
    title_naming_hint_sent: AtomicBool,
    /// Ensures the one-shot MCP worktree branch naming hint is only injected once per temporary worktree lifecycle
    branch_naming_hint_sent: AtomicBool,
    /// Guards in-flight `/clear` against concurrent sends, queue dispatches, resumes, or mode switches
    clearing: AtomicBool,
    /// Guards in-flight mode transitions (`set_mode`) against concurrent operations
    transitioning: AtomicBool,
    /// Latest committed persisted event seq (mirrors `info.last_seq` for lock-free causal tagging of live segments)
    last_seq: AtomicI64,
    /// Monotonic timestamp (ms) of the latest committed persisted event (updated under `persist_lock`)
    last_event_ts: AtomicI64,
    /// Set synchronously on session deletion so delayed broadcasts or DB writes cannot resurrect it
    deleted: AtomicBool,
}

struct FlagGuard<'a>(&'a AtomicBool);

impl Drop for FlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum ResetKind {
    Clear,
    ModeSwitch,
}

pub(crate) fn error_detail_of(e: &anyhow::Error) -> Option<ErrorDetail> {
    e.chain().find_map(|c| c.downcast_ref::<AppError>()).and_then(|a| a.detail.clone())
}

impl SessionRt {
    pub(super) fn note_persisted_event(&self, seq: i64, ts: i64) {
        self.last_seq.store(seq, Ordering::Release);
        let prev = self.last_event_ts.load(Ordering::Acquire);
        if ts > prev {
            self.last_event_ts.store(ts, Ordering::Release);
        }
    }

    fn busy_transition_error(&self) -> Option<AppError> {
        if self.deleted.load(Ordering::Acquire) {
            Some(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted"))
        } else if self.clearing.load(Ordering::Acquire) {
            Some(AppError::busy("session.clearing", "Session is clearing, please wait"))
        } else if self.transitioning.load(Ordering::Acquire) {
            Some(AppError::busy("session.switchingMode", "Session is switching mode, please wait"))
        } else if self.worktree_busy.load(Ordering::Acquire) {
            Some(AppError::busy("session.enteringWorktree", "Session is moving to a worktree, please wait"))
        } else {
            None
        }
    }

    fn reset_runtime_state(&self, kind: ResetKind) -> Option<String> {
        let SessionRt {
            info: _,
            proc,
            turn,
            queue,
            term,
            activity_push: _,
            subagents,
            delivery_lock: _,
            persist_lock: _,
            watch_active,
            worktree_busy: _,
            worktree_auto_renaming: _,
            title_auto,
            title_naming_hint_sent,
            branch_naming_hint_sent,
            clearing: _,
            transitioning: _,
            last_seq: _,
            last_event_ts,
            deleted: _,
        } = self;
        queue.lock().unwrap().clear();
        term.lock().unwrap().clear();
        proc.lock().unwrap().reset(kind);
        watch_active.store(false, Ordering::Relaxed);
        if matches!(kind, ResetKind::Clear) {
            last_event_ts.store(0, Ordering::Release);
            subagents.lock().unwrap().clear();
            branch_naming_hint_sent.store(false, Ordering::Release);
            if title_auto.load(Ordering::Acquire) {
                title_naming_hint_sent.store(false, Ordering::Release);
            }
        }
        turn.lock().unwrap().reset(kind)
    }
}

enum DeliverError {
    BeforeCommit(anyhow::Error),
    AfterCommit(anyhow::Error),
}

impl DeliverError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::BeforeCommit(e) | Self::AfterCommit(e) => e,
        }
    }
}

struct PreparedCheckpoint {
    turn: u32,
    user_seq: i64,
    base_ref: String,
    end_ref: String,
    cwd: String,
    files_changed: u32,
    added: u64,
    deleted: u64,
    paths: Vec<String>,
}

#[derive(Debug, Clone)]
struct ActiveCheckpoint {
    turn: u32,
    user_seq: i64,
    base_ref: String,
    base_tree: String,
    worktree_key: String,
    shared_concurrent: bool,
}

/// One terminal-mode process run
#[derive(Debug, Clone, Default)]
pub(crate) struct TermRun {
    pub(crate) gen: u64,
    pub(crate) start: i64,
    pub(crate) end: Option<i64>,
    /// Started with an existing tool session (`codex resume <id>`), so it creates none at startup
    pub(crate) resumed: bool,
    /// The run's process tree as sampled while running (Kiro only)
    pub(crate) pids: HashSet<u32>,
}

/// A queued message. Its images are saved to the session's upload directory when it's queued, so the queue can be
/// written to the store as is (`queues` table) and survive a daemon restart
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Queued {
    id: String,
    text: String,
    #[serde(default)]
    images: Vec<ImageRef>,
    /// The user clicked "Send now"
    #[serde(skip)]
    now: bool,
    /// `UserMessage.origin` once it is sent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    /// Sessions the user referenced with `@` in this message: read grants written when it is delivered (and only then),
    /// to whichever session delivers it, so they follow the message through a hand-off
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reads: Vec<String>,
    /// True when queued by a human client `session.send` without `origin`; applied atomically
    /// when the queued item is actually delivered into `emit_user_message`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    human_takeover: bool,
    /// Owning `SessionSchedule.id` when `origin == Some("schedule")`, used for per-schedule deduplication and cancel cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schedule_id: Option<String>,
}

impl Queued {
    fn view(&self) -> QueuedMessage {
        QueuedMessage {
            id: self.id.clone(),
            text: self.text.clone(),
            images: self.images.len() as u32,
            origin: self.origin.clone(),
            schedule_id: self.schedule_id.clone(),
        }
    }
}

/// Resolve an inherited permission mode for a child session (review, side chat, or worker):
/// keep the parent's mode when supported by the target agent, otherwise fall back to `"default"`.
pub fn inherit_permission_mode_from(supported: &[&str], parent_mode: Option<&str>) -> String {
    let want = parent_mode
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    if supported.contains(&want) {
        want.to_string()
    } else {
        "default".to_string()
    }
}

pub struct Hub {
    pub store: Store,
    sessions: Mutex<HashMap<String, Arc<SessionRt>>>,
    pub bus: broadcast::Sender<Arc<Outbound>>,
    pub settings: RwLock<DaemonSettings>,
    settings_write: Mutex<()>,
    sidebar_order_write: Mutex<()>,
    /// Limits concurrent search RPCs to 1 so searches never saturate `Store`'s 2-connection read pool
    pub(crate) search_gate: Arc<tokio::sync::Semaphore>,
    pub shutdown: tokio::sync::Notify,
    pub desktop: crate::computer_use::Desktop,
    /// The AI browser (`yi_browser`), one Chrome per session that turned it on
    pub browsers: crate::browser::Browsers,
    /// Host personal long-term memory (`yi_memory`), shared across all AI tools
    pub memories: crate::memory::Memories,
    /// Read-only related-session MCP gateway (`yi_session`) for side chats and parent conversations
    pub session_mcp: crate::session_mcp::SessionMcp,
    /// Strictly read-only AI code review MCP gateway (`yi_review`) for review side chats
    pub review_mcp: crate::review_mcp::ReviewMcp,
    /// Unified host control-plane MCP gateway (`yi_console`)
    pub console_mcp: crate::console_mcp::ConsoleMcp,
    /// Multi-agent collaboration orchestration manager (`Run -> Task -> Attempt`)
    pub collab: crate::collab::CollabManager,
    /// Daemon-hosted scheduled task runner for ordinary structured AI sessions
    pub schedules: crate::scheduler::SessionScheduler,
    /// Daemon-hosted Bot/Task MCP gateway (`yi_bot` / `yi_task`)
    pub bot_mcp: crate::bot_mcp::BotMcp,
    /// Client MCP bridge (`yi_notes` and desktop remote control)
    pub clients: crate::clientmcp::Clients,
    /// Daemon-hosted Bot orchestration engine & YCP v1 connector gateway
    pub bots: std::sync::OnceLock<Arc<yi_bots::Engine>>,
    /// Unified registry of built-in and custom ACP AI agents (also owns instance-scoped detection cache)
    pub agents: Arc<crate::agents::AgentRegistry>,
    /// Each agent's most recently reported model list (persisted, used for new sessions)
    tool_models: Mutex<HashMap<String, Vec<ModelOption>>>,
    /// Each agent's most recently reported slash commands (memory only)
    tool_commands: Mutex<HashMap<String, Vec<SlashCommand>>>,
    /// Single-flight deduplication for concurrent cold-session skill probes
    command_flights: Arc<CommandFlights>,
    /// Per-agent multi-account credential profiles & failover configuration
    pub accounts: Arc<crate::accounts::AccountManager>,
    /// Interactive / device-auth account login manager
    pub logins: Arc<crate::account_login::LoginManager>,
    /// Monotonic generation bumped whenever a worktree branch is mutated or authoritatively synced so stale background snapshots are discarded before persisting
    worktree_sync_gen: AtomicU64,
    /// Per-`(tool, acp_agent_id, external_id)` lock serializing concurrent imports / `create(resumeId)` requests
    import_locks: Mutex<HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>,
    #[cfg(test)]
    pub(crate) fail_next_spec_for: AtomicBool,
    #[cfg(test)]
    pub(crate) after_user_emit_hook: Mutex<Option<Box<dyn FnOnce(&str) + Send>>>,
    /// When set (see `test_hold_launches`), launches resolve the spec but park the command channel here
    /// instead of starting an adapter, so tests never spawn (or race with) real or stub agent processes
    #[cfg(test)]
    pub(crate) held_launches: Mutex<Option<Vec<mpsc::UnboundedReceiver<AdapterCmd>>>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateParams {
    /// v2 agent or workspace session kind (`"claude"`, `"acp:copilot"`, `"shell"`, `"files"`, `"browser"`).
    /// When omitted, falls back to legacy `tool` (+ optional `acp_agent_id`).
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub tool: String,
    pub cwd: String,
    #[serde(default)]
    pub mode: Option<SessionMode>,
    #[serde(default)]
    pub title: Option<String>,
    /// Continue an existing tool session (history import)
    #[serde(default)]
    pub resume_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// default / acceptEdits / bypass / plan
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Custom command line for the shell tool or terminal mode
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    /// Deferred first message sent after file uploads (`later = true` in NewSession):
    /// used only for pre-create console slash authorization and worktree branch seed derivation;
    /// never delivered automatically by `Hub::create`.
    #[serde(default)]
    pub pending_prompt: Option<String>,
    /// Images sent with the first message (chat mode only)
    #[serde(default)]
    pub images: Vec<IncomingImage>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
    /// Bottom terminal panel: the chat session it belongs to
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Shared workspace/worktree directory for persistent bottom-panel terminals (`tmux`-backed, survives chat deletions)
    #[serde(default)]
    pub workspace_dir: Option<String>,
    /// Start as a hidden side chat attached to `parent_id`, inheriting a compact digest of the parent's recent context
    #[serde(default)]
    pub side_chat: bool,
    /// Continue with another tool: the session this one takes over from (see `hand_over`)
    #[serde(default)]
    pub handoff_from: Option<String>,
    /// Cursor model parameters chosen on the new session page {id: value}; ids or values the model lacks are dropped
    #[serde(default)]
    pub model_config: HashMap<String, String>,
    /// Extra system prompt (see `SessionInfo::append_system_prompt`)
    #[serde(default)]
    pub append_system_prompt: Option<String>,
    /// MCP servers served by a client (chat mode of the six AI tools only)
    #[serde(default)]
    pub client_mcp: Vec<ClientMcp>,
    /// Whether a side chat inherits valid `client_mcp` entries from its parent session (`None` defaults to `true`)
    #[serde(default)]
    pub inherit_parent_client_mcp: Option<bool>,
    /// The Bot this session belongs to
    #[serde(default)]
    pub bot: Option<BotLink>,
    /// Start with Computer Use enabled right away (AI chat mode on supported hosts only)
    #[serde(default)]
    pub computer_use: bool,
    /// Start with the AI browser (`yi_browser`) enabled (AI chat mode only)
    #[serde(default)]
    pub browser_use: bool,
    /// Configured account id to bind this session to (when omitted, uses the tool's active account if configured)
    #[serde(default)]
    pub account_id: Option<String>,
    /// Selected custom ACP agent id when `tool == "acp"`
    #[serde(default)]
    pub acp_agent_id: Option<String>,
    /// Read-only cross-tool AI code review metadata (implies `side_chat = true`)
    #[serde(default)]
    pub review: Option<ReviewMeta>,
    /// Create a managed Git worktree for this session (`~/.yi-console/worktrees/...`)
    #[serde(default)]
    pub worktree: bool,
    /// Optional branch name for the new worktree (defaults to `yi/<name>`)
    #[serde(default)]
    pub worktree_branch: Option<String>,
    /// Optional base branch/ref for the new worktree (defaults to HEAD)
    #[serde(default)]
    pub worktree_base: Option<String>,
    /// Existing container profile id to share (for `ToolKind::Browser`)
    #[serde(default)]
    pub browser_profile_id: Option<String>,
    /// Existing container profile id to clone into a new container (for `ToolKind::Browser`)
    #[serde(default)]
    pub browser_clone_from: Option<String>,
    /// Display name for a newly created browser container
    #[serde(default)]
    pub browser_profile_name: Option<String>,
    /// Container color tag (`blue` / `green` / `orange` / `purple` / `rose` / `teal`)
    #[serde(default)]
    pub browser_color: Option<String>,
    /// Initial URL for the first tab of a `ToolKind::Browser` session
    #[serde(default)]
    pub browser_url: Option<String>,
    /// Whether to preserve container cookies/cache when deleting this browser session (default true)
    #[serde(default)]
    pub browser_persist: Option<bool>,
    /// Optional initial engine for `ToolKind::Browser` (defaults to `Native` locally; remote peers enforce `Cdp`)
    #[serde(default)]
    pub browser_engine: Option<BrowserEngine>,
    /// Multi-agent collaboration Worker metadata (`collab` domain, daemon-internal only)
    #[serde(skip)]
    pub collab: Option<yi_proto::CollabWorkerMeta>,
    /// True when created by an internal AI-dispatch workflow (`console_mcp` / `collab`), daemon-internal only.
    #[serde(skip)]
    pub ai_dispatched: bool,
}

impl Hub {
    pub fn new(store: Store, settings: DaemonSettings) -> Arc<Hub> {
        let (bus, _) = broadcast::channel(4096);
        let agents = Arc::new(crate::agents::AgentRegistry::from_store(&store));
        let accounts = Arc::new(crate::accounts::AccountManager::new(agents.clone()));
        let logins = Arc::new(crate::account_login::LoginManager::new(accounts.clone(), agents.clone()));
        let hub = Arc::new(Hub {
            store,
            sessions: Mutex::new(HashMap::new()),
            bus,
            settings: RwLock::new(settings),
            settings_write: Mutex::new(()),
            sidebar_order_write: Mutex::new(()),
            search_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            shutdown: tokio::sync::Notify::new(),
            desktop: crate::computer_use::Desktop::new(),
            browsers: crate::browser::Browsers::new(),
            memories: crate::memory::Memories::default(),
            session_mcp: crate::session_mcp::SessionMcp::default(),
            review_mcp: crate::review_mcp::ReviewMcp::default(),
            console_mcp: crate::console_mcp::ConsoleMcp::default(),
            collab: crate::collab::CollabManager::default(),
            schedules: crate::scheduler::SessionScheduler::default(),
            bot_mcp: crate::bot_mcp::BotMcp::default(),
            clients: crate::clientmcp::Clients::default(),
            bots: std::sync::OnceLock::new(),
            agents,
            tool_models: Mutex::new(
                std::fs::read(models_path())
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default(),
            ),
            tool_commands: Mutex::new(HashMap::new()),
            command_flights: Arc::new(CommandFlights::default()),
            accounts,
            logins,
            worktree_sync_gen: AtomicU64::new(0),
            import_locks: Mutex::new(HashMap::new()),
            #[cfg(test)]
            fail_next_spec_for: AtomicBool::new(false),
            #[cfg(test)]
            after_user_emit_hook: Mutex::new(None),
            #[cfg(test)]
            held_launches: Mutex::new(None),
        });
        hub.collab.attach_hub(Arc::downgrade(&hub));
        hub.restore();
        hub
    }

    /// Permission modes supported by `agent_id` in `mode` (delegated to `self.agents`).
    pub fn permission_modes_for(&self, agent_id: &AgentId, mode: SessionMode) -> &'static [&'static str] {
        let settings = self.settings.read().unwrap().clone();
        self.agents.permission_modes_for(agent_id, mode, &settings)
    }

    /// Resolve an inherited permission mode for `agent_id` from `parent_mode`.
    pub fn inherit_permission_mode_for(
        &self,
        agent_id: &AgentId,
        mode: SessionMode,
        parent_mode: Option<&str>,
    ) -> String {
        inherit_permission_mode_from(self.permission_modes_for(agent_id, mode), parent_mode)
    }

    #[cfg(test)]
    pub(crate) fn with_accounts(
        store: Store,
        settings: DaemonSettings,
        accounts: Arc<crate::accounts::AccountManager>,
    ) -> Arc<Hub> {
        let (bus, _) = broadcast::channel(4096);
        let agents = accounts.agents().clone();
        let logins = Arc::new(crate::account_login::LoginManager::new(accounts.clone(), agents.clone()));
        let hub = Arc::new(Hub {
            store,
            sessions: Mutex::new(HashMap::new()),
            bus,
            settings: RwLock::new(settings),
            settings_write: Mutex::new(()),
            sidebar_order_write: Mutex::new(()),
            search_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            shutdown: tokio::sync::Notify::new(),
            desktop: crate::computer_use::Desktop::new(),
            browsers: crate::browser::Browsers::new(),
            memories: crate::memory::Memories::default(),
            session_mcp: crate::session_mcp::SessionMcp::default(),
            review_mcp: crate::review_mcp::ReviewMcp::default(),
            console_mcp: crate::console_mcp::ConsoleMcp::default(),
            collab: crate::collab::CollabManager::default(),
            schedules: crate::scheduler::SessionScheduler::default(),
            bot_mcp: crate::bot_mcp::BotMcp::default(),
            clients: crate::clientmcp::Clients::default(),
            bots: std::sync::OnceLock::new(),
            agents,
            tool_models: Mutex::new(HashMap::new()),
            tool_commands: Mutex::new(HashMap::new()),
            command_flights: Arc::new(CommandFlights::default()),
            accounts,
            logins,
            worktree_sync_gen: AtomicU64::new(0),
            import_locks: Mutex::new(HashMap::new()),
            #[cfg(test)]
            fail_next_spec_for: AtomicBool::new(false),
            #[cfg(test)]
            after_user_emit_hook: Mutex::new(None),
            #[cfg(test)]
            held_launches: Mutex::new(None),
        });
        hub.collab.attach_hub(Arc::downgrade(&hub));
        hub.restore();
        hub
    }

    fn get(&self, id: &str) -> Result<Arc<SessionRt>> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "session.notFound",
                    format!("Session not found: {id}"),
                )
                .param("id", id)
                .into()
            })
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        let rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let mut v: Vec<SessionInfo> = rts
            .into_iter()
            .map(|s| s.info.lock().unwrap().clone())
            .collect();
        v.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        v
    }

    /// Broadcast a global notification event to all non-tool connected clients.
    pub fn publish_global(&self, method: &'static str, params: Value) {
        self.publish(None, method, params);
    }

    pub fn info(&self, id: &str) -> Result<SessionInfo> {
        Ok(self.get(id)?.info.lock().unwrap().clone())
    }

    pub fn subscription_info(&self, id: &str) -> Result<SessionInfo> {
        let rt = self.get(id)?;
        let gen = rt.proc.lock().unwrap().generation;
        let info = rt.info.lock().unwrap().clone();
        let settings = self.settings.read().unwrap().clone();
        if let Some(agent) = self.agents.resolve_session(&info, &settings) {
            agent.on_subscribe_refresh(self, &rt, gen);
        }
        self.info(id)
    }

    fn spec_for(
        &self,
        info: &SessionInfo,
        replay: bool,
        cols: u16,
        rows: u16,
    ) -> Result<StartSpec> {
        #[cfg(test)]
        if self.fail_next_spec_for.swap(false, Ordering::AcqRel) {
            bail!("test forced spec_for failure");
        }
        let settings = self.settings.read().unwrap().clone();
        let session_kind = info.session_kind().map_err(|_| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "acp.agentRequired",
                "Missing custom ACP agent ID",
            )
        })?;
        let agent = match &session_kind {
            SessionKind::Agent(agent_id) => {
                let a = self.agents.resolve(agent_id, &settings).ok_or_else(|| {
                    if let Some(slug) = agent_id.custom_acp_slug() {
                        let fallback_name = info
                            .acp_agent_name
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(slug);
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "acp.agentNotFound",
                            format!("Custom ACP agent not found: {fallback_name}"),
                        )
                        .param("name", fallback_name)
                    } else {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "session.toolNotFound",
                            format!("{} was not found on this machine", agent_id.as_str()),
                        )
                        .param("tool", agent_id.as_str())
                        .param("agent", agent_id.as_str())
                    }
                })?;
                a.validate_create(info.mode, &settings)?;
                Some(a)
            }
            SessionKind::Shell | SessionKind::Files | SessionKind::Browser => None,
        };
        let program = if let Some(ref a) = agent {
            a.resolve_program(&settings)?
        } else {
            crate::tools::resolve_non_ai_program(&session_kind, &settings).ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "session.toolNotFound",
                    format!("{} was not found on this machine", info.tool.as_str()),
                )
                .param("tool", info.tool.as_str())
            })?
        };
        let resolved = info
            .agent_id()
            .and_then(|id| self.accounts.resolve(&id, info.account_id.as_deref()));
        let mut resume = info.external_id.clone();
        let mut session_id = None;
        let mut extra_args = crate::tools::extra_args_for_agent(
            info.agent_id()
                .as_ref()
                .map(AgentId::as_str)
                .unwrap_or(info.tool.as_str()),
            &settings,
        );
        let mut env = resolved.as_ref().map(|r| r.env.clone()).unwrap_or_default();
        let mut auth_method = resolved.as_ref().and_then(|r| r.auth_method.clone());
        let mut acp_agent_id = None;
        let mut acp_agent_name = None;
        let mut acp_login_hint = None;
        let mut acp_pass_mcp = true;
        let mut acp_bypass_args = vec![];
        let mut acp_bypass_env = std::collections::BTreeMap::new();
        if let Some(ref a) = agent {
            a.prepare_launch(&mut crate::agents::LaunchContext {
                hub: self,
                info,
                settings: &settings,
                program: &program,
                resolved_account: resolved.as_ref(),
                resume: &mut resume,
                session_id: &mut session_id,
                extra_args: &mut extra_args,
                env: &mut env,
                auth_method: &mut auth_method,
                acp_agent_id: &mut acp_agent_id,
                acp_agent_name: &mut acp_agent_name,
                acp_login_hint: &mut acp_login_hint,
                acp_pass_mcp: &mut acp_pass_mcp,
                acp_bypass_args: &mut acp_bypass_args,
                acp_bypass_env: &mut acp_bypass_env,
            })?;
        }
        let mut servers = if info.mode == SessionMode::Structured {
            info.agent_id()
                .as_ref()
                .map(|id| crate::mcp::selected_for_agent(&settings, id))
                .unwrap_or_default()
        } else {
            vec![]
        };
        let mut desktop = false;
        if info.mode == SessionMode::Structured && info.computer_use {
            if let Some(config) = self.desktop.mcp_config(&info.id) { servers.push(crate::mcp::desktop(config)?); desktop = true; }
        }
        if info.mode == SessionMode::Structured && (info.browser_use || self.ensure_copilot_browser(info)) {
            if let Some(config) = self.browsers.mcp_config(&info.id) { servers.push(crate::mcp::browser(config)?); }
        }
        let mcp_fingerprint = if info.mode == SessionMode::Structured {
            self.session_launch_fingerprint(&settings, info, desktop, resolved.as_ref())
        } else {
            mcp_fingerprint(&[], false)
        };
        let is_structured_ai = info.mode == SessionMode::Structured && agent.is_some();
        let supports_mcp = is_structured_ai
            && agent.as_ref().is_some_and(|a| a.capabilities(&settings).mcp);
        let mut memory_prompt = None;
        if supports_mcp && settings.memory.enabled {
            let readonly_session = info.bot.is_some() || info.collab.is_some();
            memory_prompt = self
                .memories
                .build_l0_prompt(Path::new(&info.cwd), &settings, readonly_session);
        }
        // Unified host control-plane MCP (`yi_console`):
        // - Non-Bot structured sessions always mount `yi_console` (memory + session + review + worktree + collab).
        // - Bot structured sessions mount `yi_console` only when host memory is enabled (strictly read-only memory.*).
        let mut console_mcp_mounted = false;
        if supports_mcp && (info.bot.is_none() || settings.memory.enabled) {
            let readonly_memory = info.bot.is_some() || info.collab.is_some();
            if self
                .console_mcp
                .ensure_session(&info.id, Path::new(&info.cwd), readonly_memory)
                .is_ok()
            {
                if let Some(config) = self.console_mcp.mcp_config(&info.id) {
                    servers.push(crate::mcp::console(config)?);
                    console_mcp_mounted = true;
                }
            }
        }
        if info.bot.is_some() && !supports_mcp {
            let name = info.session_kind_str();
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.toolUnsupported",
                format!("Bot and task sessions require an AI agent with MCP enabled: {name}"),
            )
            .param("tool", name.as_str())
            .into());
        }
        let mut allow_mcp = vec![];
        if supports_mcp {
            for m in &info.client_mcp {
                servers.push(self.clients.server_config(&info.id, &m.name)?);
                allow_mcp.push(m.name.clone());
            }
            if let Some(ref link) = info.bot {
                let srv = match link.role.as_str() {
                    "bot" => Some(crate::bot_mcp::BOT_SERVER),
                    "task" => Some(crate::bot_mcp::TASK_SERVER),
                    _ => None,
                };
                if let Some(srv) = srv {
                    servers.push(self.bot_mcp.server_config(&info.id, srv)?);
                    allow_mcp.push(srv.to_string());
                    // Mount progressive-disclosure external connector MCP gateway (`yi_mcp`: mcp_guide + mcp_call)
                    servers.push(self.bot_mcp.server_config(&info.id, crate::bot_mcp::EXT_MCP_SERVER)?);
                    allow_mcp.push(crate::bot_mcp::EXT_MCP_SERVER.to_string());
                }
            }
        }
        let mcp_servers = agent
            .as_ref()
            .map(|a| a.inject_mcp(&servers, &mut extra_args))
            .unwrap_or_default();
        let mut fork_session = false;
        let mut fork_fallback_handoff = None;
        if info.side_chat
            && info.review.is_none()
            && info.mode == SessionMode::Structured
            && crate::capabilities::policy::allows_parent_context_injection(info)
        {
            if let Some(pid) = info.parent_id.as_deref() {
                if resume.is_none() {
                    if let Some((_, parent_ext)) = self.can_native_fork_side(info) {
                        resume = Some(parent_ext);
                        fork_session = true;
                        fork_fallback_handoff = Some(self.side_context_digest(pid));
                        if let Ok(rt) = self.get(&info.id) {
                            let need_framing = {
                                let mut turn_rt = rt.turn.lock().unwrap();
                                std::mem::take(&mut turn_rt.side_context_pending)
                                    && turn_rt.pending_handoff.is_none()
                            };
                            if need_framing {
                                let framing = self.side_chat_native_framing(pid);
                                let mut turn_rt = rt.turn.lock().unwrap();
                                if turn_rt.pending_handoff.is_none() {
                                    turn_rt.pending_handoff = Some(framing);
                                }
                            }
                        }
                    } else if let Ok(rt) = self.get(&info.id) {
                        let need_digest = {
                            let mut turn_rt = rt.turn.lock().unwrap();
                            std::mem::take(&mut turn_rt.side_context_pending)
                                && turn_rt.pending_handoff.is_none()
                        };
                        if need_digest {
                            let digest = self.side_context_digest(pid);
                            let mut turn_rt = rt.turn.lock().unwrap();
                            if turn_rt.pending_handoff.is_none() {
                                turn_rt.pending_handoff = Some(digest);
                            }
                        }
                    }
                }
            }
        }
        if !info.side_chat
            && info.mode == SessionMode::Structured
            && info.tool.has_process()
            && info.tool != ToolKind::Shell
            && resume.is_none()
        {
            if let Ok(rt) = self.get(&info.id) {
                let need_handoff = rt.turn.lock().unwrap().pending_handoff.is_none();
                if need_handoff && self.store.count_user_messages(&info.id).unwrap_or(0) > 0 {
                    if let Some(digest) = self.handoff_digest(&info.id) {
                        let mut turn_rt = rt.turn.lock().unwrap();
                        if turn_rt.pending_handoff.is_none() {
                            turn_rt.pending_handoff = Some(digest);
                        }
                    }
                }
            }
        }
        let system_prompt = info.append_system_prompt.clone().filter(|_| is_structured_ai);
        // A new tool session has not seen the prompt yet; `launch` also sets this after the prompt changed
        let system_notice = system_prompt.is_some() && resume.is_none();
        let memory_notice = memory_prompt.is_some() && resume.is_none();
        let allow_client_mcp_instructions =
            is_structured_ai && supports_mcp && allows_client_mcp_instructions(info);
        let client_mcp_instructions = allow_client_mcp_instructions
            .then(|| {
                let mut parts: Vec<String> = Vec::new();
                if console_mcp_mounted {
                    if let Some(inst) =
                        crate::console_mcp::build_session_instructions(self, info, &settings)
                    {
                        parts.push(inst);
                    }
                }
                for m in &info.client_mcp {
                    if let Some(inst) = m
                        .instructions
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(inst.to_string());
                    }
                }
                (!parts.is_empty()).then(|| parts.join("\n\n"))
            })
            .flatten();
        let client_mcp_notice = client_mcp_instructions.is_some() && resume.is_none();
        let account_handoff = if info.mode == SessionMode::Structured
            && resume.is_some()
            && !fork_session
            && agent
                .as_ref()
                .is_some_and(|a| a.needs_resume_account_handoff(info.account_id.is_some()))
        {
            self.handoff_digest(&info.id)
        } else {
            None
        };
        let models = self
            .sessions
            .lock()
            .unwrap()
            .get(&info.id)
            .cloned()
            .map(|rt| self.models_for(&rt))
            .unwrap_or_else(|| {
                if let Some(aid) = info.agent_id() {
                    let scope = self.agent_model_scope(&aid, info.account_id.as_deref());
                    self.saved_or_fallback_for(&aid, scope.as_deref())
                } else {
                    self.saved_or_fallback(
                        info.tool,
                        self.model_scope(info.tool, info.account_id.as_deref(), info.acp_agent_id.as_deref()).as_deref(),
                    )
                }
            });
        let effort = self.sanitize_effort_for_info(info, info.model.as_deref(), info.effort.clone(), &models);
        Ok(StartSpec {
            agent: info.agent_id(),
            tool: info.tool,
            mode: info.mode,
            cwd: PathBuf::from(&info.cwd),
            resume,
            session_id,
            replay,
            replay_skip: 0,
            model: info.model.clone(),
            effort,
            model_config_options: info.model_config_options.clone(),
            permission_mode: info.permission_mode.clone().unwrap_or_else(|| "default".into()),
            command: info.command.clone(),
            program,
            extra_args,
            mcp_servers,
            mcp_fingerprint,
            allow_mcp,
            system_notice,
            system_prompt,
            memory_prompt,
            memory_notice,
            client_mcp_instructions,
            client_mcp_notice,
            cols,
            rows,
            // tmux keeps AI terminal sessions and standalone shells alive across daemon restarts. Bottom-panel shells
            // (parent_id set) run as plain ptys, like VS Code's integrated terminal
            tmux: ((info.mode == SessionMode::Terminal || info.tool == ToolKind::Shell) && info.parent_id.is_none())
                .then_some(())
                .filter(|_| settings.terminal_tmux.unwrap_or(true) && crate::tmux::program().is_some())
                .map(|_| crate::tmux::session_name(&info.id)),
            env,
            env_unset: resolved.as_ref().map(|r| r.env_unset.clone()).unwrap_or_default(),
            account_id: resolved.as_ref().map(|r| r.id.clone()),
            data_dir: resolved.as_ref().and_then(|r| r.data_dir.clone()),
            auth_method,
            account_handoff,
            fork_session,
            fork_fallback_handoff,
            acp_agent_id,
            acp_agent_name,
            acp_login_hint,
            acp_pass_mcp,
            acp_bypass_args,
            acp_bypass_env,
            display_name: agent
                .as_ref()
                .map(|a| a.display_name().to_string())
                .unwrap_or_else(|| info.tool.as_str().to_string()),
            sample_process_tree: agent
                .as_ref()
                .and_then(|a| a.terminal())
                .is_some_and(|t| t.sample_process_tree()),
        })
    }

    fn launch(self: &Arc<Self>, rt: &Arc<SessionRt>, spec: StartSpec) -> Result<()> {
        self.launch_inner(rt, spec, false).map(|_| ())
    }

    /// Launch only if no process is currently running; otherwise return the existing command channel.
    /// Prevents concurrent `session.resume` (prewarm) and `session.send` (`deliver`) from racing past `spec_for`
    /// and overwriting a newly launched process (which would silently drop the delivered prompt).
    fn launch_if_stopped(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        spec: StartSpec,
    ) -> Result<mpsc::UnboundedSender<AdapterCmd>> {
        self.launch_inner(rt, spec, true)
    }

    fn cleanup_deleted_proxies(&self, sid: &str) {
        self.revoke_desktop(sid);
        self.desktop.release_proxy(sid);
        self.browsers.release_proxy(sid);
        self.memories.remove_session(sid);
        self.session_mcp.remove_session(sid);
        self.review_mcp.remove_session(sid);
        self.console_mcp.remove_session(sid);
        self.bot_mcp.remove_session(sid);
        self.clients.forget(sid);
    }

    fn launch_inner(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        mut spec: StartSpec,
        only_if_stopped: bool,
    ) -> Result<mpsc::UnboundedSender<AdapterCmd>> {
        if !spec.tool.has_process() {
            return Err(AppError::unsupported("session.filesNoProcess", "Files sessions have no process").into());
        }
        let sid = rt.info.lock().unwrap().id.clone();
        if rt.deleted.load(Ordering::Acquire) {
            self.cleanup_deleted_proxies(&sid);
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        if only_if_stopped {
            if let Some(existing) = self.running_tx(rt) {
                return Ok(existing);
            }
        }
        if spec.mode == SessionMode::Structured && spec.tool != ToolKind::Shell {
            self.make_room(&sid);
        }
        let (tx, rx, gen) = {
            let mut proc = rt.proc.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                drop(proc);
                self.cleanup_deleted_proxies(&sid);
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            if only_if_stopped {
                if let Some(existing) = proc.running_tx() {
                    return Ok(existing);
                }
            }
            if std::mem::take(&mut proc.prompt_dirty) {
                spec.system_notice = spec.system_prompt.is_some();
            }
            if std::mem::take(&mut proc.client_mcp_notice_dirty) {
                spec.client_mcp_notice = spec.client_mcp_instructions.is_some();
            }
            proc.generation += 1;
            let gen = proc.generation;
            let (tx, rx) = mpsc::unbounded_channel();
            proc.cmd = Some(tx.clone());
            proc.launched_mode = spec.permission_mode.clone();
            let launch_agent_key = spec_command_agent_key(&spec);
            let launch_scope = spec
                .agent
                .as_ref()
                .and_then(|a| a.custom_acp_slug())
                .or_else(|| {
                    spec.acp_agent_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .or(spec.account_id.as_deref());
            let launch_key =
                command_cache_key(&launch_agent_key, &spec.cwd.to_string_lossy(), launch_scope);
            if proc.commands_key.as_deref() != Some(launch_key.as_str()) {
                proc.clear_commands();
            }
            proc.launched_account = spec.account_id.clone();
            proc.mcp_fingerprint = spec.mcp_fingerprint.clone();
            proc.restart_pending = false;
            rt.watch_active.store(false, std::sync::atomic::Ordering::Relaxed);
            (tx, rx, gen)
        };
        // Retire any in-flight live buffers or sealed pre-steer prefixes from the previous generation
        // under `persist_lock -> turn` before the new adapter process spawns (prevents cross-gen id collisions).
        {
            let _persist = rt.persist_lock.lock().unwrap();
            let mut turn_rt = rt.turn.lock().unwrap();
            turn_rt.live_text.clear();
            turn_rt.live_thinking.clear();
            turn_rt.sealed_text.clear();
            turn_rt.sealed_thinking.clear();
        }
        // The new tool process starts its own desktop, browser, memory, session and client MCP proxies
        self.desktop.release_proxy(&sid);
        self.browsers.release_proxy(&sid);
        self.memories.release_proxy(&sid);
        self.session_mcp.release_proxy(&sid);
        self.review_mcp.release_proxy(&sid);
        self.console_mcp.release_proxy(&sid);
        self.bot_mcp.release_proxy(&sid);
        self.clients.release_proxies(&sid);
        let settings = self.settings.read().unwrap().clone();
        let process_owned_term = spec.mode == SessionMode::Terminal
            && spec
                .agent
                .as_ref()
                .and_then(|id| self.agents.resolve(id, &settings))
                .or_else(|| self.agents.resolve_legacy(spec.tool, spec.acp_agent_id.as_deref(), &settings))
                .and_then(|a| a.terminal().map(|t| t.tracking_strategy()))
                == Some(crate::agents::TerminalTrackingStrategy::ProcessOwned);
        if process_owned_term {
            let mut proc = rt.proc.lock().unwrap();
            let now = now_ms();
            for r in proc.runs.iter_mut().filter(|r| r.end.is_none()) {
                r.end = Some(now);
            }
            proc.runs.push(TermRun { gen, start: now, resumed: spec.resume.is_some(), ..Default::default() });
            let n = proc.runs.len();
            if n > 20 {
                proc.runs.drain(..n - 20);
            }
        }
        let em = Emitter {
            hub: self.clone(),
            sid: sid.clone(),
            gen,
        };
        if rt.deleted.load(Ordering::Acquire) {
            rt.proc.lock().unwrap().clear_cmd_for_generation(gen);
            self.cleanup_deleted_proxies(&sid);
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        em.status(SessionStatus::Starting, None);
        #[cfg(test)]
        if let Some(held) = self.held_launches.lock().unwrap().as_mut() {
            held.push(rx);
            return Ok(tx);
        }
        if spec.mode == SessionMode::Terminal || spec.tool == ToolKind::Shell {
            if let Some((cols, rows)) = rt.proc.lock().unwrap().term_size {
                spec.cols = cols;
                spec.rows = rows;
                adapters::start_with_registry(&self.agents, &settings, spec, em, rx);
            } else {
                tokio::spawn(start_when_sized(spec, em, rx));
            }
        } else {
            adapters::start_with_registry(&self.agents, &settings, spec, em, rx);
        }
        Ok(tx)
    }

    pub(crate) fn running_tx(&self, rt: &SessionRt) -> Option<mpsc::UnboundedSender<AdapterCmd>> {
        rt.proc.lock().unwrap().running_tx()
    }

    pub fn publish(&self, session_id: Option<String>, method: &'static str, params: Value) {
        let _ = self.bus.send(Arc::new(Outbound {
            session_id,
            method,
            params,
        }));
    }

    fn broadcast_updated(&self, info: &SessionInfo) {
        self.publish(
            None,
            methods::EV_SESSION_UPDATED,
            serde_json::to_value(info).unwrap_or(Value::Null),
        );
    }

    pub(super) fn prefer_zh_reply(&self, info: &SessionInfo) -> bool {
        let lang = self.settings.read().unwrap().ui_lang.clone();
        match lang.as_deref() {
            Some("zh") => true,
            Some("en") => false,
            _ => info.title.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
        }
    }

    fn restart_continue_text(&self, info: &SessionInfo) -> String {
        if self.prefer_zh_reply(info) { RESTART_CONTINUE_ZH } else { RESTART_CONTINUE_EN }.to_string()
    }

    /// The continue message, aligned with the UI language last reported by a client; before any client reported one, guess from the session title
    fn continue_text(&self, info: &SessionInfo) -> String {
        if self.prefer_zh_reply(info) { CONTINUE_ZH } else { CONTINUE_EN }.to_string()
    }

    fn alive(&self, sid: &str, gen: u64) -> Option<Arc<SessionRt>> {
        let rt = self.get(sid).ok()?;
        if rt.deleted.load(Ordering::Acquire) {
            return None;
        }
        let cur = rt.proc.lock().unwrap().generation;
        (cur == gen || gen == 0).then_some(rt)
    }

    pub fn session_supports_mcp(&self, info: &SessionInfo) -> bool {
        let settings = self.settings.read().unwrap().clone();
        self.agents
            .resolve_session(info, &settings)
            .is_some_and(|a| a.capabilities(&settings).mcp)
    }

    fn session_launch_fingerprint(
        &self,
        settings: &DaemonSettings,
        info: &SessionInfo,
        desktop: bool,
        resolved: Option<&crate::accounts::ResolvedAccount>,
    ) -> String {
        let mut base = launch_fingerprint(settings, info, desktop);
        // The yi_browser entry, like computer use: turning it off reloads the tool on the next message
        if info.mode == SessionMode::Structured && (info.browser_use || self.is_browser_copilot(info)) && self.browsers.enabled(&info.id) {
            base.push_str("+browser");
        }
        // Only the master memory switch enters the fingerprint, never memory contents (preserves KV cache).
        // Enabled is the default, so mark only the non-default disabled state to keep the default fingerprint invariant.
        let agent = self.agents.resolve_session(info, settings);
        if info.mode == SessionMode::Structured
            && agent.as_ref().is_some_and(|a| a.capabilities(settings).mcp)
            && !settings.memory.enabled
        {
            base.push_str("-memory");
        }
        if let Some(acc) = resolved {
            base.push('+');
            base.push_str(&acc.fingerprint);
        }
        if let Some(a) = agent {
            let perm = info.permission_mode.as_deref().unwrap_or("default");
            if let Some(extra) = a.extra_launch_fingerprint(settings, perm) {
                base.push('+');
                base.push_str(&extra);
            }
        }
        base
    }

    pub(super) fn display_name(&self, info: &SessionInfo) -> String {
        let settings = self.settings.read().unwrap().clone();
        if let Some(agent) = self.agents.resolve_session(info, &settings) {
            return agent.display_name().to_string();
        }
        match info.session_kind() {
            Ok(SessionKind::Shell) => "Terminal".to_string(),
            Ok(SessionKind::Files) => "Files".to_string(),
            Ok(SessionKind::Browser) => "Web Browser".to_string(),
            Ok(SessionKind::Agent(id)) => info
                .acp_agent_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(id.as_str())
                .to_string(),
            Err(_) => info
                .acp_agent_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("ACP")
                .to_string(),
        }
    }
}

fn new_rt(info: SessionInfo) -> SessionRt {
    let max_checkpoint_turn = info.checkpoints.iter().map(|c| c.turn).max().unwrap_or(0);
    let title_auto = info.title_auto || info.title.trim().is_empty();
    let last_seq = info.last_seq;
    SessionRt {
        info: Mutex::new(info),
        proc: Mutex::new(ProcessRt::new()),
        turn: Mutex::new(TurnRt::new(max_checkpoint_turn)),
        queue: Mutex::new(VecDeque::new()),
        term: Mutex::new(VecDeque::new()),
        activity_push: Mutex::new((0, false)),
        subagents: Mutex::new(HashMap::new()),
        delivery_lock: Mutex::new(()),
        persist_lock: Mutex::new(()),
        watch_active: AtomicBool::new(false),
        worktree_busy: AtomicBool::new(false),
        worktree_auto_renaming: AtomicBool::new(false),
        title_auto: AtomicBool::new(title_auto),
        title_naming_hint_sent: AtomicBool::new(false),
        branch_naming_hint_sent: AtomicBool::new(false),
        clearing: AtomicBool::new(false),
        transitioning: AtomicBool::new(false),
        last_seq: AtomicI64::new(last_seq),
        last_event_ts: AtomicI64::new(0),
        deleted: AtomicBool::new(false),
    }
}

/// What the automatic continue sends (wording follows Claude Code's own auto-continue)
/// What "continue" sends after a daemon restart cut a turn off
const RESTART_CONTINUE_ZH: &str = "Your last turn was cut off by a restart of the background service, and any command it was running has stopped. Check the current state first, then finish the interrupted task; do not repeat work that is already complete. Respond in Simplified Chinese.";
const RESTART_CONTINUE_EN: &str = "Your last turn was cut off by a restart of the background service, and any command it was running has stopped. Check the current state first, then finish the interrupted task; do not repeat work that is already complete.";
const CONTINUE_ZH: &str =
    "Your usage limit has reset. Continue the task you were working on when the limit was reached; do not repeat work that is already complete. Respond in Simplified Chinese.";
const CONTINUE_EN: &str =
    "Your usage limit has reset. Continue the task you were working on when the limit was reached; do not repeat work that is already complete.";
const FAILOVER_CONTINUE_ZH: &str =
    "Switched to a backup account due to usage limits. Continue the task that was interrupted; do not repeat work that is already complete. Respond in Simplified Chinese.";
const FAILOVER_CONTINUE_EN: &str =
    "Switched to a backup account due to usage limits. Continue the task that was interrupted; do not repeat work that is already complete.";
const SWITCH_CONTINUE_ZH: &str =
    "Switched to a backup account. Continue the task that was interrupted by the usage limit; do not repeat work that is already complete. Respond in Simplified Chinese.";
const SWITCH_CONTINUE_EN: &str =
    "Switched to a backup account. Continue the task that was interrupted by the usage limit; do not repeat work that is already complete.";

/// True when `trimmed` is one of the daemon's synthetic auto-continue / failover prompts.
pub(crate) fn is_system_continue_prompt(trimmed: &str) -> bool {
    matches!(
        trimmed,
        RESTART_CONTINUE_ZH
            | RESTART_CONTINUE_EN
            | CONTINUE_ZH
            | CONTINUE_EN
            | FAILOVER_CONTINUE_ZH
            | FAILOVER_CONTINUE_EN
            | SWITCH_CONTINUE_ZH
            | SWITCH_CONTINUE_EN
    )
}

/// The MCP setup a tool process was started with: the user's servers and whether the desktop entry was attached
/// (its ticket changes on every enable, so only its presence counts)
fn mcp_fingerprint(servers: &[yi_proto::McpServerConfig], desktop: bool) -> String {
    format!("{}{}", crate::mcp::fingerprint(servers), if desktop { "+desktop" } else { "" })
}

/// Whether `info` is a top-level structured AI chat session allowed to receive
/// Client MCP capability instructions (via both `StartSpec` and MCP `initialize`).
pub(crate) fn allows_client_mcp_instructions(info: &SessionInfo) -> bool {
    info.mode == SessionMode::Structured
        && info.tool.has_process()
        && info.tool != ToolKind::Shell
        && info.review.is_none()
        && !info.side_chat
        && info.bot.is_none()
        && info.collab.is_none()
}

/// Fingerprint key for Client MCP entries: only server name, client id, and sorted tool names affect
/// whether a live session needs a process restart; `instructions`, `offline` text, and tool descriptions/schemas
/// are intentionally excluded so settings or copy updates never restart running sessions or break KV cache.
fn client_mcp_fingerprint_keys(list: &[ClientMcp]) -> Vec<(&str, &str, Vec<&str>)> {
    let mut keys: Vec<(&str, &str, Vec<&str>)> = list
        .iter()
        .map(|m| {
            let mut tools: Vec<&str> = m
                .tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .collect();
            tools.sort_unstable();
            (m.name.as_str(), m.client_id.as_str(), tools)
        })
        .collect();
    keys.sort_unstable_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    keys
}

/// What a chat-mode process was started with: host MCP servers, computer use, bot role and the appended
/// system prompt. When it no longer matches, the next message of an idle session restarts the process
fn launch_fingerprint(settings: &DaemonSettings, info: &SessionInfo, desktop: bool) -> String {
    let selected = info
        .agent_id()
        .as_ref()
        .map(|id| crate::mcp::selected_for_agent(settings, id))
        .unwrap_or_default();
    let base = mcp_fingerprint(&selected, desktop);
    let bot_role = info.bot.as_ref().map(|b| b.role.as_str());
    if bot_role.is_none() && info.client_mcp.is_empty() && info.append_system_prompt.is_none() {
        return base;
    }
    let client_mcp_keys = client_mcp_fingerprint_keys(&info.client_mcp);
    let extra = serde_json::to_vec(&(bot_role, &client_mcp_keys, &info.append_system_prompt)).unwrap_or_default();
    format!("{base}+{:x}", md5::compute(extra))
}

#[cfg(test)]
pub(crate) fn test_set_tool(hub: &Hub, id: &str, tool: ToolKind) {
    hub.get(id).unwrap().info.lock().unwrap().tool = tool;
}

#[cfg(test)]
pub(crate) fn test_set_acp_agent(hub: &Hub, id: &str, agent_id: &str) {
    let rt = hub.get(id).unwrap();
    let mut i = rt.info.lock().unwrap();
    i.tool = ToolKind::Acp;
    i.acp_agent_id = Some(agent_id.into());
}

#[cfg(test)]
pub(crate) fn test_info(hub: &Hub, id: &str) -> SessionInfo {
    hub.get(id).unwrap().info.lock().unwrap().clone()
}

#[cfg(test)]
pub(crate) fn test_set_model(hub: &Hub, id: &str, model: &str, options: Vec<ModelConfigOption>) {
    let rt = hub.get(id).unwrap();
    let mut i = rt.info.lock().unwrap();
    i.model = Some(model.into());
    i.model_config_options = options;
}

#[cfg(test)]
pub(crate) fn test_set_permission_mode(hub: &Hub, id: &str, mode: &str) {
    hub.get(id).unwrap().info.lock().unwrap().permission_mode = Some(mode.into());
}

#[cfg(test)]
pub(crate) fn test_pending_handoff(hub: &Hub, id: &str) -> Option<String> {
    hub.get(id).unwrap().turn.lock().unwrap().pending_handoff.clone()
}

#[cfg(test)]
pub(crate) fn test_set_restart_pending(hub: &Hub, id: &str, pending: bool) {
    hub.get(id).unwrap().proc.lock().unwrap().restart_pending = pending;
}

#[cfg(test)]
pub(crate) fn test_restart_pending(hub: &Hub, id: &str) -> bool {
    hub.get(id).unwrap().proc.lock().unwrap().restart_pending
}

#[cfg(test)]
pub(crate) fn test_watch_active(hub: &Hub, id: &str) -> bool {
    hub.get(id).unwrap().watch_active.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn test_set_open_turn(hub: &Hub, id: &str, started_at: i64) {
    hub.get(id).unwrap().info.lock().unwrap().turn = Some(TurnInfo { started_at, ..Default::default() });
}

#[cfg(test)]
pub(crate) fn test_attach_mock_adapter(
    hub: &Hub,
    id: &str,
    status: SessionStatus,
) -> mpsc::UnboundedReceiver<AdapterCmd> {
    let rt = hub.get(id).unwrap();
    let info = {
        let mut i = rt.info.lock().unwrap();
        i.status = status;
        i.clone()
    };
    let resolved = info
        .agent_id()
        .and_then(|aid| hub.accounts.resolve(&aid, info.account_id.as_deref()));
    let expected = hub.session_launch_fingerprint(
        &hub.settings.read().unwrap(),
        &info,
        false,
        resolved.as_ref(),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let mut proc = rt.proc.lock().unwrap();
    proc.mcp_fingerprint = expected;
    proc.cmd = Some(tx);
    rx
}

/// An emitter for a running chat session "s" in a fresh in-memory hub, for adapter tests; keep the receiver alive
#[cfg(test)]
/// Make agent launches offline for this hub: built-in agents resolve to stub executables and launches park
/// their command channel instead of starting an adapter. Tests that need a session at a given status attach
/// a mock adapter with `test_attach_mock_adapter`.
pub(crate) fn test_hold_launches(hub: &Hub) {
    test_stub_agent_binaries(&mut hub.settings.write().unwrap());
    *hub.held_launches.lock().unwrap() = Some(Vec::new());
}

#[cfg(test)]
/// Point every built-in agent without an explicit override at a stub executable so tests that resolve
/// agent binaries (session create, collab spawn, deferred relaunch) never depend on CLIs installed on the
/// machine. CI runners have none of them; developer machines would otherwise spawn the real CLIs.
pub(crate) fn test_stub_agent_binaries(settings: &mut DaemonSettings) {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| tempfile::tempdir().unwrap().keep());
    for agent in crate::agents::AgentRegistry::new(false).builtins() {
        let id = agent.id().as_str();
        if settings.effective_agent_override(id).is_some_and(|o| !o.command.is_empty()) {
            continue;
        }
        let stub = dir.join(format!("stub-{id}"));
        if !stub.exists() {
            std::fs::write(&stub, b"").unwrap();
        }
        settings.tools.insert(
            id.to_string(),
            yi_proto::ToolOverride { command: stub.display().to_string(), ..Default::default() },
        );
    }
}

#[cfg(test)]
pub(crate) fn test_emitter() -> (Arc<Hub>, Emitter, mpsc::UnboundedReceiver<AdapterCmd>) {
    // Accounts of its own: the host's (`Hub::new` reads ~/.yi-console) would decide which account lists belong to
    let dir = tempfile::tempdir().unwrap().keep();
    let accounts = Arc::new(crate::accounts::test_manager(dir.join("base"), dir.join("home")));
    let hub = Hub::with_accounts(Store::open_memory().unwrap(), DaemonSettings::default(), accounts);
    let rx = tests::live(&hub, "s", SessionMode::Structured, SessionStatus::Running, 0);
    let em = Emitter { hub: hub.clone(), sid: "s".into(), gen: 0 };
    (hub, em, rx)
}

#[cfg(test)]
impl Hub {
    pub(crate) fn test_insert_session(
        &self,
        info: SessionInfo,
    ) -> Option<mpsc::UnboundedReceiver<AdapterCmd>> {
        let id = info.id.clone();
        let status = info.status;
        let rt = Arc::new(new_rt(info));
        self.sessions.lock().unwrap().insert(id.clone(), rt);
        Some(test_attach_mock_adapter(self, &id, status))
    }

    pub(crate) fn test_clear_cmd(&self, id: &str) {
        if let Ok(rt) = self.get(id) {
            rt.proc.lock().unwrap().cmd = None;
        }
    }

    pub(crate) fn test_take_held_launches(&self) -> Vec<mpsc::UnboundedReceiver<AdapterCmd>> {
        self.held_launches
            .lock()
            .unwrap()
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub(crate) fn test_set_auto_resume(&self, id: &str, at: i64) {
        if let Ok(rt) = self.get(id) {
            rt.info.lock().unwrap().auto_resume = Some(AutoResume {
                at,
                resets_at: at - AUTO_RESUME_DELAY_MS,
                limit: Some("five_hour".into()),
            });
        }
    }

    pub(crate) fn test_set_status(&self, id: &str, status: SessionStatus) {
        if let Ok(rt) = self.get(id) {
            rt.info.lock().unwrap().status = status;
        }
    }
}
