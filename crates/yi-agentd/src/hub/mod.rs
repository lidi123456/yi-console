//! Hub: the session manager. Holds the runtime state of every session and handles event numbering, persistence and broadcasting.

pub(crate) mod deliver;
mod emit;
mod failover;
pub(crate) mod models;
mod rewind;
pub(crate) mod terminal;
mod worktree;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod chaos_tests;

pub use emit::Emitter;
pub use worktree::{EnterWorktreeOutcome, RenameSessionMetaOpts, RenameWorktreeOpts};
pub(crate) use deliver::{leading_slash_token, strip_handoff_prefix};
pub(crate) use terminal::{match_runs_by_pid_lock, match_runs_by_start_window, RunRef};

use crate::adapters::{self, AdapterCmd, Prompt, PromptImage, StartSpec};
use crate::store::Store;
use crate::util::{now_ms, truncate};
use anyhow::{anyhow, bail, Result};
use models::{base_model, models_path, SessionModels};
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

    /// After a daemon restart, the old tool processes are all gone, so mark everything exited. Queued messages come
    /// back held (`queue_paused` = restart): what the user meant to send next may no longer fit, so they wait for "resume"
    fn restore(&self) {
        let Ok(list) = self.store.load_sessions() else {
            return;
        };
        let mut queues: HashMap<String, VecDeque<Queued>> = self
            .store
            .load_queues()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(id, items)| serde_json::from_str(&items).ok().map(|q| (id, q)))
            .collect();
        let active_schedule_counts = self
            .store
            .active_schedule_counts_by_session()
            .unwrap_or_default();
        let max_seqs = self.store.max_seqs_by_session().ok();
        const REPAIRED_UPDATED_AT_META_KEY: &str = "migration_repaired_updated_at_v1";
        let repaired_updated_at_done = self
            .store
            .meta_get(REPAIRED_UPDATED_AT_META_KEY)
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        let mut all_saves_ok = true;
        let mut interrupted = vec![];
        let mut map = self.sessions.lock().unwrap();
        let settings = self.settings.read().unwrap().clone();
        for mut info in list {
            // Authoritative count always comes from `session_schedules`, never stale `sessions` JSON.
            info.active_schedule_count = active_schedule_counts.get(&info.id).copied().unwrap_or(0);
            info.model_config_pending = false;
            // Sessions from before the parameter cache (or not started since) take cached parameters; an old
            // `model[k=v,…]` string becomes the base model once its values are populated.
            if info.model_config_options.is_empty() {
                if let Some(agent) = self.agents.resolve_session(&info, &settings) {
                    if agent.model_policy().supports_model_config() {
                        if let Some(options) = info
                            .model
                            .as_deref()
                            .and_then(|m| self.cached_config_for(agent.id(), m))
                        {
                            info.model_config_options = options;
                            info.model = info
                                .model
                                .as_deref()
                                .map(|m| agent.model_policy().normalize_model_id(m).to_string());
                        }
                    }
                }
            }
            let cached_list = if let Some(aid) = info.agent_id() {
                let scope = self.agent_model_scope(&aid, info.account_id.as_deref());
                self.saved_or_fallback_for(&aid, scope.as_deref())
            } else {
                self.saved_or_fallback(
                    info.tool,
                    self.model_scope(info.tool, info.account_id.as_deref(), info.acp_agent_id.as_deref())
                        .as_deref(),
                )
            };
            let clean_effort = self.sanitize_effort_for_info(
                &info,
                info.model.as_deref(),
                info.effort.clone(),
                &cached_list,
            );
            let mut needs_save = false;
            if info.effort != clean_effort {
                info.effort = clean_effort;
                needs_save = true;
            }
            let queue = queues
                .remove(&info.id)
                .filter(|_| info.tool.has_process() && info.mode == SessionMode::Structured)
                .unwrap_or_default();
            info.queued = queue.iter().map(Queued::view).collect();
            // Preserve sequence monotonicity across crashes mid-/clear or mid-rewind so sequence
            // numbers are never reused downward.
            let db_max_seq = match &max_seqs {
                Some(m) => m.get(&info.id).copied().unwrap_or(0),
                None => self.store.max_seq(&info.id).unwrap_or(0),
            };
            let next_last_seq = info.last_seq.max(db_max_seq);
            if next_last_seq != info.last_seq {
                info.last_seq = next_last_seq;
                needs_save = true;
            }
            // A chat turn still running when the daemon stopped was cut off with its process. Terminal sessions in tmux
            // keep running, so only chat mode counts. A session in Starting only had an active turn if `turn.ended_at`
            // is still `None` (persisting `Status::Starting` alone bumps `last_seq` to 1 with no open turn).
            let has_open_turn = info.turn.as_ref().is_some_and(|t| t.ended_at.is_none());
            let cut = info.tool.has_process()
                && info.mode == SessionMode::Structured
                && (matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                    || (info.status == SessionStatus::Starting && has_open_turn));
            if cut {
                info.restart_interrupted = true;
                interrupted.push(info.id.clone());
            }
            // A hold from before the restart (paused by hand, interrupted, handed off) keeps its reason
            info.queue_paused = if queue.is_empty() {
                None
            } else {
                info.queue_paused.take().or_else(|| Some("restart".to_string()))
            };
            if info.computer_use || info.browser_use || info.browser_profile_id.is_some() {
                info.computer_use = false;
                info.browser_use = false;
                info.browser_profile_id = None;
                needs_save = true;
            }
            if !info.tool.has_process() {
                // Files sessions have no process: always idle
                if info.status != SessionStatus::Idle {
                    info.status = SessionStatus::Idle;
                    needs_save = true;
                }
            } else if info.status != SessionStatus::Exited || cut {
                info.status = SessionStatus::Exited;
                needs_save = true;
            }
            // The process that asked or was busy is gone, and its background tasks with it (they were saved with the
            // info; a resumed tool only sends task_notification for them, not another background_tasks_changed).
            // Clear transient runtime fields and finalize open turns BEFORE persisting to SQLite so a subsequent
            // restart never reloads stale approvals, background tasks, or unclosed turns.
            if info.pending.take().is_some() {
                needs_save = true;
            }
            if info.pending_permissions != 0 {
                info.pending_permissions = 0;
                needs_save = true;
            }
            if !info.background_tasks.is_empty() {
                info.background_tasks.clear();
                needs_save = true;
            }
            if !repaired_updated_at_done || info.updated_at <= 0 {
                match self
                    .store
                    .repaired_updated_at(&info.id, info.created_at, info.updated_at)
                {
                    Ok(Some(repaired)) => {
                        info.updated_at = repaired;
                        needs_save = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        crate::warn!(
                            "failed to check updated_at repair for session {}: {e:#}",
                            info.id
                        );
                        all_saves_ok = false;
                    }
                }
            }
            let stopped = info.updated_at;
            if let Some(t) = &mut info.turn {
                if t.activity.take().is_some() {
                    needs_save = true;
                }
                if t.ended_at.is_none() {
                    t.ended_at = Some(stopped);
                    needs_save = true;
                }
            }
            if needs_save && self.store.save_session(&info).is_err() {
                all_saves_ok = false;
            }
            let rt = new_rt(info);
            *rt.queue.lock().unwrap() = queue;
            let id = rt.info.lock().unwrap().id.clone();
            map.insert(id, Arc::new(rt));
        }
        if !repaired_updated_at_done && all_saves_ok {
            let _ = self.store.meta_set(REPAIRED_UPDATED_AT_META_KEY, "1");
        }
        let mut orphaned_confirms = Vec::new();
        if let Ok(pending) = self.store.load_console_pending_confirms() {
            let mut valid = Vec::new();
            for p in pending {
                if (p.session_id.is_empty() && p.principal_id.is_some())
                    || map.contains_key(&p.session_id)
                {
                    valid.push(p);
                } else {
                    orphaned_confirms.push(p.confirm_id);
                }
            }
            self.console_mcp.load_pending_confirms(valid);
        }
        let cutoff = crate::util::now_ms().saturating_sub(24 * 3600 * 1000);
        let _ = self.store.prune_idempotency(cutoff);
        drop(map);
        for cid in orphaned_confirms {
            if let Err(e) = self.store.delete_console_pending_confirm(&cid) {
                crate::warn!("failed to delete orphaned confirm {cid}: {e}");
            }
        }
        for id in interrupted {
            self.emit_inner(&id, 0, EventBody::Interrupted { reason: "restart".into() }, false, false);
        }
        self.collab.hydrate_from_store(self);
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

    /// One-shot startup migration retiring the legacy single global `browser/profiles/persistent` folder into a named
    /// `browser_profiles` container (marked `is_default` when `settings.browser.persistent_profile` was enabled).
    pub fn migrate_legacy_persistent_profile(&self) {
        const META_KEY: &str = "browser.migrated_persistent_profile_v1";
        if self.store.meta_get(META_KEY).ok().flatten().as_deref() == Some("1") {
            return;
        }
        let was_enabled = self.settings.read().unwrap().browser.persistent_profile;
        let candidate_id = format!("bp-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let migrated_disk = crate::browser::migrate_legacy_persistent_dir(&candidate_id).unwrap_or(false);
        if migrated_disk || was_enabled {
            let has_default = self.store.default_browser_profile().ok().flatten().is_some();
            if migrated_disk {
                let now = now_ms();
                let prof = BrowserProfile {
                    id: candidate_id,
                    name: "Saved Logins".to_string(),
                    color: "blue".to_string(),
                    is_default: was_enabled && !has_default,
                    created_at: now,
                    updated_at: now,
                };
                let _ = self.store.save_browser_profile(&prof);
            } else if was_enabled && !has_default {
                if let Ok(mut existing) = self.store.list_browser_profiles() {
                    if let Some(first) = existing.first_mut() {
                        first.is_default = true;
                        let _ = self.store.save_browser_profile(first);
                    }
                }
            }
            if was_enabled {
                let _guard = self.settings_write.lock().unwrap();
                let mut next = self.settings.read().unwrap().clone();
                if next.browser.persistent_profile {
                    next.browser.persistent_profile = false;
                    let _ = crate::settings::save(&next);
                    *self.settings.write().unwrap() = next;
                }
            }
        }
        let _ = self.store.meta_set(META_KEY, "1");
    }

    pub(crate) fn set_session_browser_profile(&self, sid: &str, profile_id: Option<String>) {
        if let Ok(rt) = self.get(sid) {
            self.persist_info_best_effort(&rt, |info| {
                if info.browser_profile_id == profile_id {
                    return false;
                }
                info.browser_profile_id = profile_id.clone();
                true
            });
        }
    }

    fn resolve_ai_browser_profile(&self, requested: Option<&str>) -> Result<Option<BrowserProfile>> {
        match requested.map(str::trim) {
            Some(raw) if matches!(raw.to_ascii_lowercase().as_str(), "ephemeral" | "sandbox" | "temp" | "temporary" | "none") => {
                Ok(None)
            }
            Some(pid) if !pid.is_empty() => {
                if !crate::browser::is_safe_profile_id(pid) {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.invalidProfileId",
                        "Invalid container ID",
                    )
                    .into());
                }
                let prof = self.store.get_browser_profile(pid)?.ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "browser.profileNotFound",
                        format!("Browser container not found: {pid}"),
                    )
                    .param("id", pid)
                })?;
                Ok(Some(prof))
            }
            _ => self.store.default_browser_profile(),
        }
    }

    /// Kill, delete, /clear and mode switches end computer use and the AI browser
    fn revoke_desktop(&self, sid: &str) {
        let _ = self.desktop.change(sid, "stop");
        self.desktop.cancel_pending_confirms(self, sid);
        let _ = self.browsers.change(sid, "stop");
        if let Ok(rt) = self.get(sid) {
            self.persist_info_best_effort(&rt, |info| {
                if !info.computer_use && !info.browser_use && info.browser_profile_id.is_none() {
                    return false;
                }
                info.computer_use = false;
                info.browser_use = false;
                info.browser_profile_id = None;
                true
            });
        }
    }

    fn revoke_browser(&self, sid: &str) {
        let _ = self.browsers.change(sid, "stop");
        if let Ok(rt) = self.get(sid) {
            self.persist_info_best_effort(&rt, |info| {
                if !info.browser_use && info.browser_profile_id.is_none() {
                    return false;
                }
                info.browser_use = false;
                info.browser_profile_id = None;
                true
            });
        }
    }

    /// `browserUse.status`
    pub fn browser_status(&self, sid: Option<&str>) -> Value {
        let mut st = self.browsers.status(sid, &self.settings.read().unwrap());
        if let Some(pid) = st["profileId"].as_str().map(str::to_string) {
            if let Ok(Some(prof)) = self.store.get_browser_profile(&pid) {
                st["profileName"] = json!(prof.name);
                st["profileColor"] = json!(prof.color);
            }
        }
        if let Ok(Some(def)) = self.store.default_browser_profile() {
            st["defaultProfileId"] = json!(def.id);
            st["defaultProfileName"] = json!(def.name);
            st["defaultProfileColor"] = json!(def.color);
        }
        st
    }

    /// `session.browserUse`: enable / stop / pause / resume / setProfile. For AI sessions this toggles `yi_browser`; for
    /// `ToolKind::Browser` sessions and File Panel CDP views (`fpweb-...`) it controls the persistent container Chrome directly.
    pub async fn browser_use(self: &Arc<Self>, sid: &str, action: &str, p: &Value) -> Result<Value> {
        let settings = self.settings.read().unwrap().clone();
        if crate::browser::is_panel_view_id(sid) {
            if matches!(action, "stop" | "disable") {
                self.browsers.close_container_slot(sid).await;
                return Ok(self.browser_status(Some(sid)));
            }
            if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !crate::browser::is_safe_profile_id(pid) {
                    return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
                }
                if self.store.get_browser_profile(pid)?.is_none() {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "browser.profileNotFound",
                        format!("Browser container not found: {pid}"),
                    )
                    .param("id", pid)
                    .into());
                }
                self.browsers.configure_panel_view(sid, pid, &settings)?;
            }
            match action {
                "start" => self.browsers.start(sid, &settings).await?,
                "size" => self.browsers.view_size(sid, p, &settings).await?,
                "zoom" => self.browsers.view_zoom(sid, p["zoom"].as_f64().unwrap_or(1.0), &settings).await?,
                "open" | "back" | "forward" | "reload" | "tab" | "new" | "close" | "select" | "syncTabs" => {
                    self.browsers.navigate(sid, action, p, &settings).await?;
                }
                "headed" | "headless" => self.browsers.restart(sid, action == "headless", &settings).await?,
                _ => {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.unknownCommand",
                        "Unknown browser control command",
                    )
                    .into());
                }
            }
            return Ok(self.browser_status(Some(sid)));
        }

        let rt = self.get(sid)?;
        let info = rt.info.lock().unwrap().clone();
        let is_browser_session = info.tool == ToolKind::Browser;
        if !is_browser_session && (info.mode != SessionMode::Structured || !self.session_supports_mcp(&info)) {
            return Err(AppError::unsupported("browser.chatModeOnly", "AI Browser is only supported in AI chat mode").into());
        }
        if is_browser_session {
            let meta = info
                .browser
                .as_ref()
                .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
            if meta.engine != BrowserEngine::Cdp && !matches!(action, "stop" | "disable") {
                return Err(AppError::unsupported(
                    "browser.requiresCdpMode",
                    "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
                )
                .into());
            }
            if matches!(action, "start" | "size" | "zoom" | "open" | "back" | "forward" | "reload" | "tab" | "new" | "close" | "select" | "headed" | "headless") {
                self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
            }
        }
        match action {
            // The person's own use of the live view: no timeline entry
            "start" => {
                self.browsers.start(sid, &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "size" => {
                self.browsers.view_size(sid, p, &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "zoom" => {
                self.browsers.view_zoom(sid, p["zoom"].as_f64().unwrap_or(1.0), &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "open" | "back" | "forward" | "reload" | "tab" | "new" | "close" | "select" | "syncTabs" => {
                self.browsers.navigate(sid, action, p, &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "headed" | "headless" => {
                self.browsers.restart(sid, action == "headless", &settings).await?;
                if !is_browser_session {
                    self.desktop_event(sid, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: action.into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
                }
                return Ok(self.browser_status(Some(sid)));
            }
            _ => {}
        }
        if is_browser_session {
            match action {
                "stop" | "disable" => self.browsers.close_container_slot(sid).await,
                "pause" | "resume" => self.browsers.change(sid, action)?,
                _ => {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.unknownCommand",
                        "Unknown browser control command",
                    )
                    .into());
                }
            }
            return Ok(self.browser_status(Some(sid)));
        }
        if action == "setProfile" {
            let target_prof = self.resolve_ai_browser_profile(p["profileId"].as_str())?;
            if self.browsers.enabled(sid) {
                self.browsers
                    .switch_profile(
                        sid,
                        target_prof.as_ref().map(|x| x.id.as_str()),
                        target_prof.as_ref().map(|x| x.name.as_str()),
                        &settings,
                    )
                    .await?;
                self.persist_info(&rt, |info| {
                    info.browser_use = true;
                    info.browser_profile_id = target_prof.as_ref().map(|x| x.id.clone());
                    true
                })?;
                if let Some(url) = p["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    self.browsers.navigate(sid, "open", &json!({ "url": url }), &settings).await?;
                }
                return Ok(self.browser_status(Some(sid)));
            }
            // Fall through to enable when not yet enabled
        }
        if action == "enable" || action == "setProfile" {
            let hub_bg = self.clone();
            let rt_bg = rt.clone();
            let sid_bg = sid.to_string();
            let profile_id = p["profileId"].as_str().map(str::to_string);
            let settings_bg = settings.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let _delivery = rt_bg.delivery_lock.lock().unwrap();
                if let Some(err) = rt_bg.busy_transition_error() {
                    return Err(err.into());
                }
                let live_busy = {
                    let i = rt_bg.info.lock().unwrap();
                    matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                        || (i.status == SessionStatus::Starting
                            && i.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                };
                if live_busy {
                    return Err(AppError::busy("browser.stopReplyFirst", "Stop the current reply before enabling AI Browser").into());
                }
                let target_prof = hub_bg.resolve_ai_browser_profile(profile_id.as_deref())?;
                hub_bg.browsers.configure_with_profile(
                    &sid_bg,
                    target_prof.as_ref().map(|x| x.id.as_str()),
                    &settings_bg,
                )?;
                let active_pid = target_prof.map(|x| x.id);
                hub_bg.persist_info(&rt_bg, |info| {
                    info.browser_use = hub_bg.browsers.enabled(&sid_bg);
                    info.browser_profile_id = if info.browser_use { active_pid.clone() } else { None };
                    true
                })?;
                if let Err(error) = hub_bg.relaunch(&rt_bg) {
                    hub_bg.revoke_browser(&sid_bg);
                    return Err(error);
                }
                Ok(())
            })
            .await??;
            if let Some(url) = p["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                self.browsers.navigate(sid, "open", &json!({ "url": url }), &settings).await?;
            }
            self.desktop_event(sid, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: "enable".into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
            return Ok(self.browser_status(Some(sid)));
        }
        self.browsers.change(sid, action)?;
        let still_enabled = self.browsers.enabled(sid);
        let active_pid = if still_enabled { self.browsers.session_profile_id(sid) } else { None };
        self.persist_info(&rt, |info| {
            info.browser_use = still_enabled;
            info.browser_profile_id = active_pid.clone();
            true
        })?;
        self.desktop_event(sid, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: action.into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
        Ok(self.browser_status(Some(sid)))
    }

    pub fn desktop_event(&self, sid: &str, event: EventBody) { self.emit(sid, 0, event); }

    pub async fn computer_use(self: &Arc<Self>, sid: &str, action: &str) -> Result<Value> {
        let rt = self.get(sid)?;
        let info = rt.info.lock().unwrap().clone();
        if info.mode != SessionMode::Structured || !self.session_supports_mcp(&info) {
            return Err(AppError::unsupported("computerUse.chatModeOnly", "Computer Use is only supported in AI chat mode").into());
        }
        if action == "capture" {
            self.desktop.capture(self, sid).await?;
            return Ok(self.desktop.status(Some(sid)));
        }
        // macOS: open the System Settings pane of one grant ("settings:accessibility" / "settings:screenRecording")
        if let Some(kind) = action.strip_prefix("settings:") {
            self.desktop.open_settings(kind)?;
            return Ok(self.desktop.status_checked(Some(sid)).await);
        }
        if action == "enable" {
            let hub_bg = self.clone();
            let rt_bg = rt.clone();
            let sid_bg = sid.to_string();
            let relaunch_err = tokio::task::spawn_blocking(move || -> Result<Option<anyhow::Error>> {
                let _delivery = rt_bg.delivery_lock.lock().unwrap();
                if let Some(err) = rt_bg.busy_transition_error() {
                    return Err(err.into());
                }
                let live_busy = {
                    let i = rt_bg.info.lock().unwrap();
                    matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                        || (i.status == SessionStatus::Starting
                            && i.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                };
                if live_busy {
                    return Err(AppError::busy("computerUse.stopReplyFirst", "Stop the current reply before enabling Computer Use").into());
                }
                // Scope covers the whole desktop so the model picks windows itself
                hub_bg.desktop.configure(&sid_bg)?;
                hub_bg.persist_info(&rt_bg, |info| {
                    info.computer_use = hub_bg.desktop.status(Some(&sid_bg))["enabled"] == true;
                    true
                })?;
                // Attach the new MCP entry while continuing the same CLI session.
                match hub_bg.relaunch(&rt_bg) {
                    Ok(()) => Ok(None),
                    Err(error) => {
                        hub_bg.revoke_desktop(&sid_bg);
                        Ok(Some(error))
                    }
                }
            })
            .await??;
            if let Some(error) = relaunch_err {
                self.desktop.close_if_idle().await;
                return Err(error);
            }
            // Pre-warm the native desktop driver & window list cache only after relaunch succeeds
            // so a failed enable never leaves an orphan driver process behind.
            let warm_hub = self.clone();
            tokio::spawn(async move {
                warm_hub.desktop.warmup().await;
            });
        } else {
            self.desktop.change(sid, action)?;
            if matches!(action, "disable" | "stop" | "pause") {
                self.desktop.cancel_pending_confirms(self, sid);
            }
            self.desktop.close_if_idle().await;
            self.persist_info(&rt, |info| {
                info.computer_use = self.desktop.status(Some(sid))["enabled"] == true;
                true
            })?;
        }
        // Turning off does not interrupt the reply (the user stops it if they want); the revoked ticket refuses further desktop calls.
        self.desktop_event(sid, EventBody::ComputerUse { action_id: uuid::Uuid::new_v4().to_string(), tool: action.into(), status: "control".into(), message: String::new(), duration_ms: 0, images: vec![] });
        Ok(self.desktop.status_checked(Some(sid)).await)
    }

    /// Refresh after the current turn, or lazily before the next message of an idle session.
    pub fn mcp_settings_changed(&self, old: &DaemonSettings, new: &DaemonSettings) {
        let mem_toggled = old.memory.enabled != new.memory.enabled;
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            let need_restart = {
                let info = rt.info.lock().unwrap();
                let aid = info.agent_id();
                let perm = info.permission_mode.as_deref().unwrap_or("default");
                let agent_new = self.agents.resolve_session(&info, new);
                let agent_old = self.agents.resolve_session(&info, old);
                let agent_changed = match (&agent_old, &agent_new) {
                    (Some(a), Some(_)) => a.settings_changed(old, new, perm),
                    (None, None) => false,
                    _ => true,
                };
                let supports_mcp = agent_new.as_ref().is_some_and(|a| a.capabilities(new).mcp);
                let old_mcp = aid
                    .as_ref()
                    .map(|id| crate::mcp::selected_for_agent(old, id))
                    .unwrap_or_default();
                let new_mcp = aid
                    .as_ref()
                    .map(|id| crate::mcp::selected_for_agent(new, id))
                    .unwrap_or_default();
                info.mode == SessionMode::Structured
                    && matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                    && (old_mcp != new_mcp
                        || (mem_toggled && supports_mcp)
                        || agent_changed)
            };
            if need_restart {
                rt.proc.lock().unwrap().restart_pending = true;
            }
        }
    }

    /// Broadcast updated unified AI agent detection status to all connected clients.
    /// `server.rs` projects `EV_AGENTS_UPDATED` into legacy `EV_ACP_AGENTS_UPDATED` for v1 connections.
    pub fn agents_changed(&self, agents: Vec<AgentInfo>) {
        let _ = self.bus.send(Arc::new(Outbound {
            session_id: None,
            method: methods::EV_AGENTS_UPDATED,
            params: json!({ "agents": agents }),
        }));
    }

    /// Broadcast that host personal memories or pending proposals changed.
    pub fn memory_changed(&self) {
        let _ = self.bus.send(Arc::new(Outbound {
            session_id: None,
            method: methods::EV_MEMORY_CHANGED,
            params: json!({}),
        }));
    }

    /// Change what a session was launched with (client MCP servers, appended system prompt, Bot link). A running turn
    /// keeps its process and restarts when it ends; an idle process restarts before the next message (`send`)
    fn update_launch(&self, id: &str, change: impl FnOnce(&mut SessionInfo) -> Result<bool>) -> Result<SessionInfo> {
        let rt = self.get(id)?;
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let (info, relaunch) = {
            let mut info = rt.info.lock().unwrap();
            let relaunch = change(&mut info)?;
            (info.clone(), relaunch)
        };
        if relaunch && matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission) {
            rt.proc.lock().unwrap().restart_pending = true;
        }
        self.store.save_session(&info)?;
        self.broadcast_updated(&info);
        Ok(info)
    }

    pub fn attach_bots(&self, engine: Arc<yi_bots::Engine>) {
        let _ = self.bots.set(engine);
    }

    pub fn bots(&self) -> Result<Arc<yi_bots::Engine>> {
        self.bots.get().cloned().ok_or_else(|| {
            AppError::coded(
                error_codes::INTERNAL,
                "bots.notStarted",
                "Bot engine is not initialized",
            )
            .into()
        })
    }

    pub fn set_client_mcp(&self, id: &str, list: Vec<ClientMcp>) -> Result<SessionInfo> {
        let settings = self.settings.read().unwrap().clone();
        crate::clientmcp::validate(&list, &settings)?;
        let rt = self.get(id)?;
        let mut mark_notice_dirty = false;
        let info = self.update_launch(id, |info| {
            let supports_mcp = self
                .agents
                .resolve_session(info, &settings)
                .is_some_and(|a| a.capabilities(&settings).mcp);
            if !list.is_empty() && (info.mode != SessionMode::Structured || !supports_mcp) {
                return Err(AppError::unsupported("clientMcp.chatModeOnly", "Client MCP can only be used in AI chat mode").into());
            }
            let relaunch = client_mcp_fingerprint_keys(&info.client_mcp)
                != client_mcp_fingerprint_keys(&list);
            if relaunch {
                let prev_with_instructions: HashSet<&str> = info
                    .client_mcp
                    .iter()
                    .filter(|m| m.instructions.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    .map(|m| m.name.as_str())
                    .collect();
                mark_notice_dirty = list.iter().any(|m| {
                    m.instructions
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                        && !prev_with_instructions.contains(m.name.as_str())
                });
            }
            info.client_mcp = list;
            Ok(relaunch)
        })?;
        if mark_notice_dirty {
            rt.proc.lock().unwrap().client_mcp_notice_dirty = true;
        }
        Ok(info)
    }

    pub fn set_system_prompt(&self, id: &str, prompt: Option<String>) -> Result<SessionInfo> {
        let prompt = prompt.filter(|s| !s.trim().is_empty());
        let rt = self.get(id)?;
        let mut changed = false;
        let info = self.update_launch(id, |info| {
            changed = info.append_system_prompt != prompt;
            info.append_system_prompt = prompt;
            Ok(changed)
        })?;
        if changed {
            rt.proc.lock().unwrap().prompt_dirty = true;
        }
        Ok(info)
    }

    pub fn set_bot(&self, id: &str, bot: Option<BotLink>) -> Result<SessionInfo> {
        let adopting = bot.is_some();
        let info = self.update_launch(id, |info| {
            if bot.is_some()
                && (info.mode != SessionMode::Structured || !self.session_supports_mcp(info))
            {
                let name = info.session_kind_str();
                return Err(AppError::coded(
                    error_codes::UNSUPPORTED,
                    "bots.toolUnsupported",
                    format!("Bot and task sessions require an AI agent with MCP enabled: {name}"),
                )
                .param("tool", name.as_str())
                .into());
            }
            if bot.as_ref().is_some_and(|b| b.role == "task") {
                info.user_taken_over = false;
            }
            info.bot = bot;
            Ok(false)
        })?;
        if adopting {
            self.schedules.pause_for_bot_adoption(self, id);
            return self.info(id);
        }
        Ok(info)
    }

    /// Active scheduled task ID if the session is currently executing an unattended scheduled turn.
    pub fn active_schedule_id(&self, sid: &str) -> Option<String> {
        self.get(sid)
            .ok()
            .and_then(|rt| rt.turn.lock().unwrap().active_schedule_id.clone())
    }

    /// Update in-memory `SessionInfo.active_schedule_count` (derived from `session_schedules`)
    /// and broadcast `EV_SESSION_UPDATED` when changed.
    pub fn set_active_schedule_count(&self, sid: &str, count: u32) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let updated = {
            let mut info = rt.info.lock().unwrap();
            if info.active_schedule_count == count {
                return;
            }
            info.active_schedule_count = count;
            info.clone()
        };
        self.broadcast_updated(&updated);
    }

    /// Broadcast a global notification event to all non-tool connected clients.
    pub fn publish_global(&self, method: &'static str, params: Value) {
        self.publish(None, method, params);
    }

    /// Remove any queued scheduled trigger(s) from `sid`'s pending queue (e.g. when a schedule
    /// is paused, deleted, or the session is adopted by a Bot).
    pub fn remove_queued_schedule(&self, sid: &str, schedule_id: Option<&str>) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let _delivery = rt.delivery_lock.lock().unwrap();
        let removed = {
            let mut q = rt.queue.lock().unwrap();
            let before = q.len();
            q.retain(|it| {
                if it.origin.as_deref() != Some(crate::scheduler::SCHEDULE_ORIGIN) {
                    return true;
                }
                match schedule_id {
                    Some(target) => it.schedule_id.as_deref() != Some(target),
                    None => false,
                }
            });
            q.len() != before
        };
        if removed {
            self.sync_queue(&rt);
        }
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

    /// Delegate native disk task-plan synchronization to the session's `AiAgent`.
    pub(crate) fn sync_native_plan_dir(&self, id: &str, gen: u64, config_dir: &Path) -> bool {
        let Ok(info) = self.info(id) else {
            return false;
        };
        let settings = self.settings.read().unwrap().clone();
        let Some(agent) = self.agents.resolve_session(&info, &settings) else {
            return false;
        };
        agent.sync_native_plan_dir(self, id, gen, config_dir)
    }

    /// Persist & emit a native disk-backed task-plan snapshot if changed.
    /// Returns whether the native task list owns this session's plan, even if the last read needs retrying.
    pub(crate) fn sync_native_plan_snapshot(
        &self,
        id: &str,
        gen: u64,
        dir: PathBuf,
        entries: Option<Vec<PlanEntry>>,
    ) -> bool {
        let Ok(rt) = self.get(id) else { return false };
        let previous = {
            let turn_rt = rt.turn.lock().unwrap();
            turn_rt
                .native_plan
                .as_ref()
                .filter(|(path, _)| *path == dir)
                .map(|(_, entries)| entries.clone())
        };
        let Some(entries) = entries else {
            return previous.is_some();
        };
        if rt.proc.lock().unwrap().generation != gen {
            return false;
        }
        if previous.as_ref().is_some_and(|last| last == &entries) {
            return true;
        }
        let event = EventBody::Plan { entries: entries.clone(), session_scoped: true };
        if previous.is_some() || self.store.last_plan(id).ok().flatten().as_ref() != Some(&event) {
            self.emit(id, gen, event);
        }
        if rt.proc.lock().unwrap().generation == gen {
            rt.turn.lock().unwrap().native_plan = Some((dir, entries));
        }
        true
    }

    pub fn create(self: &Arc<Self>, p: CreateParams) -> Result<SessionInfo> {
        let raw_target = p
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(p.tool.trim());
        let inherited_acp_slug = p
            .acp_agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                (raw_target == "acp")
                    .then(|| {
                        p.parent_id
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .and_then(|pid| self.info(pid).ok())
                            .and_then(|par| par.agent_id())
                            .and_then(|id| id.custom_acp_slug().map(str::to_string))
                    })
                    .flatten()
            });
        if raw_target == "acp" && inherited_acp_slug.is_none() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "acp.agentRequired",
                "Missing custom ACP agent ID",
            )
            .into());
        }
        let session_kind = SessionKind::parse(raw_target, inherited_acp_slug.as_deref())
            .map_err(|_| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "session.unknownTool",
                    format!("Unknown tool: {raw_target}"),
                )
                .param("tool", raw_target)
                .param("agent", raw_target)
            })?;
        let (tool, acp_agent_id) = match &session_kind {
            SessionKind::Shell => (ToolKind::Shell, None),
            SessionKind::Files => (ToolKind::Files, None),
            SessionKind::Browser => (ToolKind::Browser, None),
            SessionKind::Agent(id) => (
                id.legacy_tool_fallback(),
                id.custom_acp_slug().map(str::to_string),
            ),
        };
        let settings_snap = self.settings.read().unwrap().clone();
        let (agent, acp_agent_name) = match &session_kind {
            SessionKind::Agent(agent_id) => {
                let resolved_agent = self.agents.resolve(agent_id, &settings_snap).ok_or_else(|| {
                    if let Some(slug) = agent_id.custom_acp_slug() {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "acp.agentNotFound",
                            format!("Custom ACP agent not found: {slug}"),
                        )
                        .param("name", slug)
                    } else {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "session.unknownTool",
                            format!("Unknown tool: {}", agent_id.as_str()),
                        )
                        .param("tool", agent_id.as_str())
                        .param("agent", agent_id.as_str())
                    }
                })?;
                let custom_name = agent_id
                    .is_custom_acp()
                    .then(|| resolved_agent.display_name().to_string());
                (Some(resolved_agent), custom_name)
            }
            SessionKind::Shell | SessionKind::Files | SessionKind::Browser => (None, None),
        };
        let mode = match &session_kind {
            SessionKind::Shell => SessionMode::Terminal,
            SessionKind::Files | SessionKind::Browser => SessionMode::Structured,
            SessionKind::Agent(_) => p.mode.unwrap_or(SessionMode::Structured),
        };
        if let Some(ref a) = agent {
            a.validate_create(mode, &settings_snap)?;
        }
        let cwd = if session_kind == SessionKind::Browser && p.cwd.trim().is_empty() {
            crate::paths::home()
        } else {
            crate::paths::expand(&p.cwd)
        };
        if !cwd.is_dir() {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "fs.dirNotFound",
                format!("Directory not found: {}", cwd.display()),
            )
            .param("path", cwd.display().to_string())
            .into());
        }
        let supports_mcp = agent
            .as_ref()
            .is_some_and(|a| a.capabilities(&settings_snap).mcp);
        if !p.client_mcp.is_empty() {
            if mode != SessionMode::Structured || !supports_mcp {
                return Err(AppError::unsupported("clientMcp.chatModeOnly", "Client MCP can only be used in AI chat mode").into());
            }
            crate::clientmcp::validate(&p.client_mcp, &settings_snap)?;
        }
        if p.computer_use && (mode != SessionMode::Structured || !supports_mcp) {
            return Err(AppError::unsupported("computerUse.chatModeOnly", "Computer Use is only supported in AI chat mode").into());
        }
        if p.browser_use && (mode != SessionMode::Structured || !supports_mcp) {
            return Err(AppError::unsupported("browser.chatModeOnly", "AI Browser is only supported in AI chat mode").into());
        }
        if p.bot.is_some() && (mode != SessionMode::Structured || !supports_mcp) {
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.toolUnsupported",
                format!(
                    "Bot and task sessions require an AI agent with MCP enabled: {}",
                    session_kind.as_str()
                ),
            )
            .param("tool", session_kind.as_str())
            .into());
        }
        let is_top_resume = !p.side_chat
            && p.review.is_none()
            && p.parent_id.as_deref().is_none_or(|s| s.trim().is_empty())
            && p.handoff_from.as_deref().is_none_or(|s| s.trim().is_empty());
        if is_top_resume {
            if let Some(rid) = p.resume_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let import_agent_key = session_kind.as_str().to_string();
                if let Some(existing_id) = self
                    .imported_external_ids()
                    .get(&(import_agent_key, rid.to_string()))
                    .cloned()
                {
                    if let Ok(rt) = self.get(&existing_id) {
                        let should_resume = {
                            let info = rt.info.lock().unwrap();
                            info.status == SessionStatus::Exited || info.status == SessionStatus::Error
                        };
                        if should_resume && self.running_tx(&rt).is_none() {
                            self.resume(&existing_id, p.cols.unwrap_or(120), p.rows.unwrap_or(32))?;
                        }
                    }
                    return self.info(&existing_id);
                }
            }
        }
        let (account_id, account_label, target_dir) = if let Some(ref ag) = agent.as_ref().filter(|a| a.accounts().is_some()) {
            let aid_id = ag.id();
            match p.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(req_id) => {
                    let acc = self
                        .accounts
                        .resolve_exact(aid_id, req_id)
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::NOT_FOUND,
                                "account.selectedNotFound",
                                format!("Selected account not found: {req_id}"),
                            )
                            .param("id", req_id)
                        })?;
                    if acc.isolation == AccountIsolation::HostActive {
                        let outcome = self.accounts.activate(aid_id, &acc.id)?;
                        if outcome.host_switched {
                            if let Some(stored) = self.accounts.get_stored(aid_id, &acc.id) {
                                self.sync_other_host_sessions(aid_id, None, &stored, "host_switched");
                            }
                            self.publish_accounts_updated(aid_id, Some(acc.id.clone()));
                        }
                    }
                    (Some(acc.id), Some(acc.label), acc.data_dir)
                }
                None => match self.accounts.resolve(aid_id, None) {
                    Some(acc) => (Some(acc.id), Some(acc.label), acc.data_dir),
                    None => (None, None, None),
                },
            }
        } else {
            (None, None, None)
        };
        if let (Some(rid), Some(aid), Some(ag)) = (
            p.resume_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            &account_id,
            agent.as_ref(),
        ) {
            if let Some(hist) = ag.history() {
                if hist.supports_account_history_copy()
                    && target_dir.is_some()
                    && !hist.session_exists(rid, target_dir.as_deref())
                {
                    let src_path = hist.session_file(rid, None);
                    self.accounts
                        .copy_session_history_from_path(ag.id(), src_path.as_deref(), aid, rid)
                        .map_err(|e| {
                            AppError::i18n(
                                "account.copySessionFailed",
                                format!("Failed to copy {} session to selected account: {e:#}", ag.id().as_str()),
                            )
                            .param("tool", ag.id().as_str())
                            .param("agent", ag.id().as_str())
                            .param_cause("cause", error_detail_of(&e), format!("{e:#}"))
                        })?;
                }
            }
        }
        let side_chat = p.side_chat || (p.review.is_some() && p.parent_id.as_deref().is_some_and(|s| !s.trim().is_empty()));
        let mut side_parent: Option<SessionInfo> = None;
        if side_chat {
            if mode != SessionMode::Structured || agent.is_none() {
                return Err(AppError::unsupported("session.sideChatAiOnly", "Side chat is only supported in AI chat mode").into());
            }
            if let Some(pid) = p.parent_id.as_deref().filter(|s| !s.trim().is_empty()) {
                let parent = self
                    .info(pid)
                    .map_err(|_| AppError::coded(error_codes::NOT_FOUND, "session.parentNotFound", "Parent session not found"))?;
                if parent.side_chat {
                    return Err(AppError::unsupported("session.sideChatNoNesting", "Cannot create a nested side chat inside another side chat").into());
                }
                side_parent = Some(parent);
            }
        }
        if p.worktree {
            let allow_collab_wt = p.collab.is_some() && side_chat && p.review.is_none();
            if mode != SessionMode::Structured
                || agent.is_none()
                || p.review.is_some()
                || (!allow_collab_wt && (side_chat || p.parent_id.is_some()))
            {
                return Err(AppError::unsupported(
                    "worktree.topLevelChatOnly",
                    "Only top-level AI chat sessions can use an isolated worktree",
                )
                .into());
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let auto_rename_seed: Option<String> = p
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| p.prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .map(str::to_string);
        let created_worktree = p.worktree;
        let (cwd, session_worktree) = if p.worktree {
            let settings = self.settings.read().unwrap().clone();
            let wt_root = crate::gitops::worktree_root(&settings);
            let codename_style = crate::gitops::effective_worktree_codename_style(&settings);
            let cwd_str = cwd.to_string_lossy().to_string();
            let explicit_wt_branch = p.worktree_branch.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let folder_name = explicit_wt_branch
                .and_then(|b| crate::gitops::sanitize_worktree_folder_name(&wt_root, &cwd_str, b))
                .unwrap_or_else(|| {
                    crate::gitops::pick_worktree_codename(&wt_root, &cwd_str, &id, codename_style)
                });
            let (auto_branch, wt_temp) = plan_session_worktree_naming(
                &settings,
                explicit_wt_branch,
                auto_rename_seed.as_deref(),
            );
            let (wt_path, wt_meta) = crate::gitops::worktree_add_session(
                &wt_root,
                &cwd_str,
                &folder_name,
                explicit_wt_branch,
                auto_branch.as_deref(),
                p.worktree_base.as_deref(),
                wt_temp,
            )?;
            (PathBuf::from(wt_path), Some(wt_meta))
        } else {
            let detected = if mode == SessionMode::Structured
                && tool.has_process()
                && tool != ToolKind::Shell
                && p.review.is_none()
                && ((!side_chat && p.parent_id.is_none()) || p.collab.is_some())
            {
                crate::gitops::detect_existing_worktree(&cwd.to_string_lossy())
            } else {
                None
            };
            (cwd, detected)
        };
        let cleanup_new_wt = |created: bool, wt_dir: &Path| {
            if created {
                let wt_root = crate::gitops::worktree_root(&self.settings.read().unwrap());
                crate::gitops::worktree_remove_best_effort(&wt_root, &wt_dir.to_string_lossy(), true, true);
            }
        };
        if p.computer_use {
            if let Err(e) = self.desktop.configure(&id) {
                cleanup_new_wt(created_worktree, &cwd);
                return Err(e);
            }
        }
        let mut initial_ai_profile_id: Option<String> = None;
        if p.browser_use {
            let settings = self.settings.read().unwrap().clone();
            let res = if let Some(parent) = side_parent.as_ref().filter(|par| par.tool == ToolKind::Browser) {
                let meta = parent
                    .browser
                    .as_ref()
                    .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
                if meta.engine != BrowserEngine::Cdp {
                    Err(AppError::unsupported(
                        "browser.switchToCdpForAskAi",
                        "Switch the browser session to Host Chrome (CDP) mode before starting Ask AI",
                    )
                    .into())
                } else {
                    initial_ai_profile_id = Some(meta.profile_id.clone());
                    self.browsers
                        .configure_container(&parent.id, &meta.profile_id, &settings)
                        .and_then(|_| self.browsers.configure_shared(&id, &parent.id, &settings))
                }
            } else {
                match self.resolve_ai_browser_profile(p.browser_profile_id.as_deref()) {
                    Ok(prof) => {
                        initial_ai_profile_id = prof.as_ref().map(|x| x.id.clone());
                        self.browsers
                            .configure_with_profile(&id, prof.as_ref().map(|x| x.id.as_str()), &settings)
                    }
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = res {
                let _ = self.desktop.change(&id, "stop");
                cleanup_new_wt(created_worktree, &cwd);
                return Err(e);
            }
        }
        let now = now_ms();
        let browser_meta = if tool == ToolKind::Browser {
            let color = normalize_browser_color(p.browser_color.as_deref());
            let initial_url = p.browser_url.as_deref().unwrap_or("").trim().to_string();
            let persist = p.browser_persist.unwrap_or(true);
            let prof = if let Some(req_pid) = p.browser_profile_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if !crate::browser::is_safe_profile_id(req_pid) {
                    return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
                }
                self.store
                    .get_browser_profile(req_pid)?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "browser.profileNotFound",
                            format!("Browser container not found: {req_pid}"),
                        )
                        .param("id", req_pid)
                    })?
            } else {
                let pid = format!("bp-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
                let name = p
                    .browser_profile_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| url_host_label(&initial_url))
                    .or_else(|| p.title.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                    .unwrap_or_else(|| {
                        let count = self.store.list_browser_profiles().map(|v| v.len() + 1).unwrap_or(1);
                        format!("Container {count}")
                    });
                let prof = BrowserProfile {
                    id: pid.clone(),
                    name,
                    color,
                    is_default: false,
                    created_at: now,
                    updated_at: now,
                };
                if let Some(src) = p.browser_clone_from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !crate::browser::is_safe_profile_id(src) || self.store.get_browser_profile(src)?.is_none() {
                        return Err(AppError::coded(
                            error_codes::NOT_FOUND,
                            "browser.cloneSourceNotFound",
                            format!("Source container to clone not found: {src}"),
                        )
                        .param("id", src)
                        .into());
                    }
                    crate::browser::clone_container_dir(src, &pid)?;
                }
                self.store.save_browser_profile(&prof)?;
                prof
            };
            Some(BrowserSessionMeta {
                profile_id: prof.id,
                profile_name: prof.name,
                color: prof.color,
                // Default to Native locally so Windows desktop gets zero-latency WebView2;
                // remote peers pass/enforce Cdp in `server.rs`.
                engine: p.browser_engine.unwrap_or(BrowserEngine::Native),
                tabs: vec![BrowserTabState {
                    id: "tab-1".into(),
                    url: initial_url,
                    title: String::new(),
                }],
                active_tab: Some("tab-1".into()),
                persist,
            })
        } else {
            None
        };
        // Dynamic model config (e.g. legacy `model[k=v,…]` strings): split into base model and cached options,
        // then overlay explicit parameter choices from the new-session form.
        let supports_model_config = agent
            .as_ref()
            .is_some_and(|a| a.model_policy().supports_model_config());
        let mut config = if supports_model_config {
            agent
                .as_ref()
                .and_then(|a| p.model.as_deref().and_then(|m| self.cached_config_for(a.id(), m)))
        } else {
            None
        };
        for o in config.iter_mut().flatten() {
            if let Some(v) = p.model_config.get(&o.id).filter(|v| o.options.iter().any(|c| &c.value == *v)) {
                o.current_value = v.clone();
            }
        }
        let model = p
            .model
            .as_deref()
            .map(|m| {
                agent
                    .as_ref()
                    .map(|a| a.model_policy().normalize_model_id(m))
                    .unwrap_or(m)
            })
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        let init_models = if let Some(ref ag) = agent {
            let scope = self.agent_model_scope(ag.id(), account_id.as_deref());
            self.saved_or_fallback_for(ag.id(), scope.as_deref())
        } else {
            self.saved_or_fallback(
                tool,
                self.model_scope(tool, account_id.as_deref(), acp_agent_id.as_deref()).as_deref(),
            )
        };
        let effort = self.sanitize_effort_for_agent(
            agent.as_ref().map(|a| a.id()),
            model.as_deref(),
            p.effort.clone(),
            &init_models,
        );
        let title = p
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| browser_meta.as_ref().map(|b| b.profile_name.clone()))
            .unwrap_or_default();
        let info = SessionInfo {
            id,
            agent: session_kind.agent_id().cloned(),
            tool,
            mode,
            cwd: cwd.display().to_string(),
            title,
            title_auto: false,
            status: if tool.has_process() { SessionStatus::Starting } else { SessionStatus::Idle },
            external_id: if tool.has_process() { p.resume_id.clone() } else { None },
            created_at: now,
            updated_at: now,
            last_process_error_at: None,
            last_seq: 0,
            pending_permissions: 0,
            usage: Usage::default(),
            model_config_pending: supports_model_config && mode == SessionMode::Structured && model.is_some() && config.is_none(),
            model_config_options: config.unwrap_or_default(),
            model,
            command: p.command.clone(),
            context_percent: None,
            permission_mode: p
                .permission_mode
                .clone()
                .filter(|m| {
                    agent
                        .as_ref()
                        .map(|a| a.permission_modes(mode))
                        .unwrap_or(&[])
                        .contains(&m.as_str())
                }),
            effort,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: p.parent_id.clone(),
            workspace_dir: p.workspace_dir.clone().filter(|s| !s.trim().is_empty()),
            side_chat,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: p.computer_use,
            browser_use: p.browser_use,
            browser_profile_id: initial_ai_profile_id,
            pending: None,
            turn: None,
            bot: p.bot.clone(),
            client_mcp: p.client_mcp.clone(),
            append_system_prompt: p.append_system_prompt.clone().filter(|s| !s.trim().is_empty()),
            account_id,
            account_label,
            checkpoints: vec![],
            review: p.review.clone(),
            collab: p.collab.clone(),
            worktree: session_worktree.clone(),
            browser: browser_meta,
            acp_agent_id,
            acp_agent_name,
            ai_dispatched: p.ai_dispatched,
            user_taken_over: false,
            active_schedule_count: 0,
        };
        if let Err(e) = self.store.save_session(&info) {
            if p.computer_use {
                let _ = self.desktop.change(&info.id, "stop");
            }
            if p.browser_use {
                let _ = self.browsers.change(&info.id, "stop");
            }
            cleanup_new_wt(created_worktree, &cwd);
            return Err(e);
        }
        let rt = Arc::new(new_rt(info.clone()));
        self.sessions
            .lock()
            .unwrap()
            .insert(info.id.clone(), rt.clone());
        if info.computer_use {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let warm_hub = self.clone();
                handle.spawn(async move {
                    warm_hub.desktop.warmup().await;
                });
            }
        }
        if info.worktree.as_ref().is_some_and(|w| w.temporary_branch) {
            let settings = self.settings.read().unwrap().clone();
            if crate::gitops::effective_worktree_naming_mode(&settings) == WorktreeNamingMode::BackgroundCli {
                if let Some(seed) = auto_rename_seed.as_deref() {
                    self.maybe_auto_rename_worktree(&info.id, seed);
                }
            }
        }
        if !tool.has_process() {
            self.broadcast_updated(&info);
            return Ok(info);
        }

        // Continuing a history session: for agents readable offline, import the history into the event log first;
        // for those that aren't, let the adapter replay it on session/load.
        let mut replay = p.resume_id.is_some();
        if let (Some(rid), Some(hist)) = (&p.resume_id, agent.as_ref().and_then(|a| a.history())) {
            if mode == SessionMode::Structured && hist.offline_readable() {
                if let Ok(evs) = hist.read_offline(rid, target_dir.as_deref()) {
                    for ev in evs {
                        self.emit(&info.id, 0, ev);
                    }
                    replay = false;
                }
            }
        }

        // Announce the session only once launch has opened its command channel: the frontend mounts a terminal on this
        // broadcast and sends pty.resize at once. Announced earlier, that resize could arrive before the channel existed,
        // was dropped ("not running"), and the shell only started after start_when_sized's 3 s timeout
        let started = self
            .spec_for(&info, replay, p.cols.unwrap_or(120), p.rows.unwrap_or(32))
            .and_then(|spec| self.launch(&rt, spec));
        if started.is_err() && (p.computer_use || p.browser_use) {
            self.revoke_desktop(&info.id);
        }
        {
            let _persist = rt.persist_lock.lock().unwrap();
            if !rt.deleted.load(Ordering::Acquire) {
                self.broadcast_updated(&rt.info.lock().unwrap());
            }
        }
        started?;
        if p.computer_use {
            self.desktop_event(
                &info.id,
                EventBody::ComputerUse {
                    action_id: uuid::Uuid::new_v4().to_string(),
                    tool: "enable".into(),
                    status: "control".into(),
                    message: String::new(),
                    duration_ms: 0,
                    images: vec![],
                },
            );
        }
        if p.browser_use {
            self.desktop_event(&info.id, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: "enable".into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
        }
        let from = p
            .handoff_from
            .filter(|f| *f != info.id)
            .and_then(|f| self.get(&f).ok().map(|rt| (f, rt)));
        if let Some((fid, frt)) = &from {
            let (from_agent, tool, acp_id) = {
                let fi = frt.info.lock().unwrap();
                (fi.agent_id(), fi.tool, fi.acp_agent_id.clone())
            };
            let ev = match from_agent {
                Some(aid) => EventBody::handoff(fid.clone(), aid, false),
                None => EventBody::handoff_legacy(fid.clone(), tool, acp_id.as_deref(), false),
            };
            self.emit(&info.id, 0, ev);
            // The new tool reads the original conversation through yi_session; the hand-off itself is the user's grant.
            // Written before the first message is sent, so the first turn can already call session_read
            if let Err(e) = crate::session_mcp::grant(self, &info.id, fid) {
                crate::warn!("failed to transfer session read access {fid} -> {}: {e}", info.id);
            }
        }
        if info.side_chat
            && info.review.is_none()
            && info.parent_id.is_some()
            && crate::capabilities::policy::allows_parent_context_injection(&info)
        {
            rt.turn.lock().unwrap().side_context_pending = true;
        }
        let images = if mode == SessionMode::Structured { p.images } else { vec![] };
        match p.prompt.filter(|s| !s.trim().is_empty()) {
            Some(prompt) => self.send(&info.id, &prompt, images, false, None)?,
            None if !images.is_empty() => self.send(&info.id, "", images, false, None)?,
            None => {}
        }
        if let Some((fid, frt)) = from {
            self.hand_over(&fid, &frt, &info);
        }
        Ok(self.info(&info.id)?)
    }

    /// Continue with another tool: the original session stops waiting to continue by itself, its queued messages move
    /// to the new session (held there, since its first turn only reports back), and it records where the work went
    fn hand_over(self: &Arc<Self>, from: &str, frt: &Arc<SessionRt>, to: &SessionInfo) {
        self.cancel_resume(from, "handoff");
        self.clear_auto_resume_paused(from);
        let items: Vec<Queued> = frt
            .queue
            .lock()
            .unwrap()
            .drain(..)
            .filter(|it| it.origin.as_deref() != Some(crate::scheduler::SCHEDULE_ORIGIN))
            .collect();
        self.sync_queue(frt);
        if let (false, Ok(rt)) = (items.is_empty(), self.get(&to.id)) {
            let dst = uploads_dir(&to.id);
            let _ = std::fs::create_dir_all(&dst);
            for r in items.iter().flat_map(|it| &it.images) {
                let src = uploads_dir(from).join(&r.id);
                if std::fs::rename(&src, dst.join(&r.id)).is_err() && std::fs::copy(&src, dst.join(&r.id)).is_ok() {
                    let _ = std::fs::remove_file(&src);
                }
            }
            rt.queue.lock().unwrap().extend(items);
            self.set_queue_paused(&rt, Some("handoff"));
            self.sync_queue(&rt);
        }
        let ev = match to.agent_id() {
            Some(aid) => EventBody::handoff(to.id.clone(), aid, true),
            None => EventBody::handoff_legacy(to.id.clone(), to.tool, to.acp_agent_id.as_deref(), true),
        };
        self.emit(from, 0, ev);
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
        if supports_mcp && (info.bot.is_none() || settings.memory.enabled) {
            let readonly_memory = info.bot.is_some() || info.collab.is_some();
            if self
                .console_mcp
                .ensure_session(&info.id, Path::new(&info.cwd), readonly_memory)
                .is_ok()
            {
                if let Some(config) = self.console_mcp.mcp_config(&info.id) {
                    servers.push(crate::mcp::console(config)?);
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
                let parts: Vec<&str> = info
                    .client_mcp
                    .iter()
                    .filter_map(|m| m.instructions.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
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

    /// Compact context: every tool understands /compact (the adapter turns it into thread/compact/start for Codex), sent as a normal message
    pub fn compact(self: &Arc<Self>, id: &str) -> Result<()> {
        let info = self.get(id)?.info.lock().unwrap().clone();
        if info.mode == SessionMode::Terminal || info.tool == ToolKind::Shell {
            return Err(AppError::unsupported("session.terminalCompactHint", "In terminal mode, type /compact directly in the terminal").into());
        }
        self.send(id, "/compact", vec![], true, None)
    }

    /// /clear: end the tool process, delete the chat history, reset usage and forget the tool session id; the next message starts a new tool session.
    /// The Yi Console session (id, title, directory, model, permission mode, bottom terminal) stays; a reply in progress is interrupted
    pub async fn clear(self: &Arc<Self>, id: &str) -> Result<()> {
        self.revoke_desktop(id);
        let rt = self.get(id)?;
        let (old, _clear_guard) = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            if rt.worktree_busy.load(Ordering::Acquire) {
                return Err(AppError::busy("session.enteringWorktree", "Session is moving to a worktree, please wait").into());
            }
            if rt.transitioning.load(Ordering::Acquire) {
                return Err(AppError::busy("session.switchingMode", "Session is switching mode, please wait").into());
            }
            if rt
                .clearing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(AppError::busy("session.clearing", "Session is clearing, please wait").into());
            }
            let guard = FlagGuard(&rt.clearing);
            {
                let i = rt.info.lock().unwrap();
                if i.mode == SessionMode::Terminal || i.tool == ToolKind::Shell {
                    return Err(AppError::unsupported("session.terminalClearHint", "In terminal mode, type /clear directly in the terminal").into());
                }
                if !i.tool.has_process() {
                    return Err(AppError::unsupported("session.filesNoConversation", "Files sessions have no conversation").into());
                }
            }
            // Invalidate the generation and bump resume_token first so late events or timers cannot race clear.
            rt.turn.lock().unwrap().resume_token += 1;
            let old = rt.proc.lock().unwrap().invalidate();
            (old, guard)
        };
        if let Some(tx) = old {
            let _ = tx.send(AdapterCmd::Kill);
            for _ in 0..40 {
                if tx.is_closed() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        let info = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Ok(());
            }
            let (info, stale_ref) = {
                let _persist = rt.persist_lock.lock().unwrap();
                if rt.deleted.load(Ordering::Acquire) {
                    return Ok(());
                }
                let info = {
                    let mut i = rt.info.lock().unwrap();
                    i.external_id = None;
                    i.synced_users = None;
                    i.usage = Default::default();
                    i.context_percent = None;
                    i.status = SessionStatus::Exited;
                    i.pending_permissions = 0;
                    i.queued.clear();
                    i.queue_paused = None;
                    i.restart_interrupted = false;
                    i.background_tasks.clear();
                    i.auto_resume = None;
                    i.auto_resume_paused = None;
                    i.limit_hits = 0;
                    i.pending = None;
                    i.turn = None;
                    i.checkpoints.clear();
                    i.clone()
                };
                let stale_ref = rt.reset_runtime_state(ResetKind::Clear);
                let _ = self.store.save_queue(id, "[]");
                self.console_mcp.clear_pending_confirms(id);
                self.store.delete_events(id)?;
                self.store.save_session(&info)?;
                self.broadcast_updated(&info);
                (info, stale_ref)
            };
            if let Some(r) = stale_ref {
                crate::gitops::delete_ref(&info.cwd, &r);
            }
            // Images and attachments in the chat are only referenced by the deleted records, so delete them too
            if safe_sid(id) {
                let _ = std::fs::remove_dir_all(uploads_dir(id));
                crate::gitops::delete_session_checkpoints(&info.cwd, id);
            }
            // seq keeps counting up; emit inside delivery_lock so no concurrent prompt interleaves before Cleared.
            self.emit(id, 0, EventBody::Cleared {});
            info
        };
        let _ = info;
        Ok(())
    }

    /// Stop a background task when supported by the tool
    pub fn stop_task(&self, id: &str, task_id: &str) -> Result<()> {
        let rt = self.get(id)?;
        let Some(task) = rt.info.lock().unwrap().background_tasks.iter().find(|t| t.id == task_id).cloned() else {
            return Err(AppError::coded(error_codes::NOT_FOUND, "bgTask.alreadyEnded", "Background task has already ended").into());
        };
        if task.unstoppable {
            return Err(AppError::unsupported("bgTask.unstoppable", "This background task cannot be stopped externally").into());
        }
        let tx = self.running_tx(&rt).ok_or_else(|| AppError::i18n("session.ended", "Session has ended"))?;
        tx.send(AdapterCmd::StopTask(task_id.to_string()))
            .map_err(|_| AppError::i18n("session.ended", "Session has ended").into())
    }

    /// Read structured read-only activity for a running or historical subagent (`session.taskEvents`).
    pub fn task_events(&self, id: &str, task_id: &str, limit: Option<usize>) -> Result<TaskEventsResponse> {
        if !crate::adapters::is_valid_task_id(task_id) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bgTask.invalidId",
                "Invalid background task identifier",
            )
            .into());
        }
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        let mem = {
            let map = rt.subagents.lock().unwrap();
            map.get(task_id)
                .or_else(|| map.values().find(|r| r.aliases.iter().any(|a| a == task_id)))
                .cloned()
        };
        let canonical_id = mem
            .as_ref()
            .map(|m| m.task_id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(task_id);
        let bg_task = info
            .background_tasks
            .iter()
            .find(|t| t.id == canonical_id || t.id == task_id || t.tool_use_id.as_deref() == Some(task_id))
            .cloned();
        let cap = limit.unwrap_or(300).clamp(1, MAX_SUBAGENT_LIVE_EVENTS);
        let data_dir = info
            .account_id
            .as_deref()
            .filter(|a| !a.is_empty())
            .zip(info.agent_id())
            .map(|(aid, agent_id)| self.accounts.profile_home(&agent_id, aid));

        let mem_events = |m: &SubagentRecord| -> (Vec<Event>, bool) {
            let total = m.events.len();
            if total > cap {
                (m.events.iter().skip(total - cap).cloned().collect(), true)
            } else {
                (m.events.iter().cloned().collect(), m.truncated)
            }
        };

        let mut resp = TaskEventsResponse {
            task_id: canonical_id.to_string(),
            agent: info.agent_id(),
            tool: info.tool,
            status: if bg_task.is_some() {
                "running".into()
            } else {
                mem.as_ref()
                    .map(|m| m.status.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".into())
            },
            description: bg_task
                .as_ref()
                .map(|b| b.description.clone())
                .filter(|d| !d.is_empty())
                .or_else(|| mem.as_ref().map(|m| m.description.clone()).filter(|d| !d.is_empty()))
                .unwrap_or_default(),
            prompt: mem.as_ref().and_then(|m| m.prompt.clone()),
            started_at: bg_task
                .as_ref()
                .map(|b| b.started_at)
                .or_else(|| mem.as_ref().and_then(|m| m.started_at)),
            ended_at: if bg_task.is_some() {
                None
            } else {
                mem.as_ref().and_then(|m| m.ended_at)
            },
            tool_uses: bg_task
                .as_ref()
                .and_then(|b| b.tool_uses)
                .or_else(|| mem.as_ref().and_then(|m| m.tool_uses)),
            total_tokens: bg_task
                .as_ref()
                .and_then(|b| b.total_tokens)
                .or_else(|| mem.as_ref().and_then(|m| m.total_tokens)),
            missing: false,
            truncated: false,
            source: mem.as_ref().and_then(|m| m.source.clone()),
            events: vec![],
        };

        let settings = self.settings.read().unwrap().clone();
        let agent_opt = self.agents.resolve_session(&info, &settings);
        let sub_driver = agent_opt.as_ref().and_then(|a| a.subagent_logs());
        let out_file = bg_task
            .as_ref()
            .and_then(|b| b.output_file.as_deref())
            .or_else(|| mem.as_ref().and_then(|m| m.output_file.as_deref()));

        if let Some(m) = mem
            .as_ref()
            .filter(|m| !m.events.is_empty() && sub_driver.is_some_and(|s| s.prefer_memory_over_disk()))
        {
            let (evs, tr) = mem_events(m);
            resp.events = evs;
            resp.truncated = tr;
            if resp.source.is_none() {
                resp.source = sub_driver.and_then(|s| s.memory_source_label(canonical_id));
            }
        } else if let Some(d) = sub_driver.and_then(|s| {
            s.read_disk_log(&info, data_dir.as_deref(), canonical_id, out_file, cap)
        }) {
            if !d.events.is_empty() || mem.as_ref().is_none_or(|m| m.events.is_empty()) {
                resp.events = d.events;
                resp.truncated = d.truncated;
            } else if let Some(m) = mem.as_ref() {
                let (evs, tr) = mem_events(m);
                resp.events = evs;
                resp.truncated = tr;
            }
            if resp.prompt.is_none() {
                resp.prompt = d.prompt;
            }
            if resp.started_at.is_none() {
                resp.started_at = d.started_at;
            }
            if resp.status != "running" && resp.ended_at.is_none() {
                resp.ended_at = d.ended_at;
            }
            if d.tool_uses > 0 {
                resp.tool_uses = Some(resp.tool_uses.unwrap_or(0).max(d.tool_uses));
            }
            if let Some(tok) = d.total_tokens {
                resp.total_tokens = Some(resp.total_tokens.unwrap_or(0).max(tok));
            }
            if d.source.is_some() {
                resp.source = d.source;
            }
            if resp.status == "unknown" {
                resp.status = "completed".into();
            }
        } else if let Some(m) = mem.as_ref().filter(|m| !m.events.is_empty()) {
            let (evs, tr) = mem_events(m);
            resp.events = evs;
            resp.truncated = tr;
        } else if bg_task.is_none() {
            resp.missing = true;
        }
        Ok(resp)
    }

    /// Restart an exited session (without sending a message), to view an ACP tool's history or reopen a terminal
    pub fn resume(self: &Arc<Self>, id: &str, cols: u16, rows: u16) -> Result<()> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        if self.running_tx(&rt).is_some() {
            return Ok(());
        }
        let info = rt.info.lock().unwrap().clone();
        if !info.tool.has_process() {
            return Ok(());
        }
        let replay = self.needs_history_replay(&info);
        let spec = self.spec_for(&info, replay, cols, rows)?;
        self.launch_if_stopped(&rt, spec).map(|_| ())
    }

    /// Return whether an external-ID session still needs ACP/adapter-side history replay on next structured launch:
    /// covers silent-imported ACP sessions before first launch (`last_seq == 0`), offline-empty imports,
    /// and ACP sessions whose prior `session/load` recorded only an error with 0 user messages.
    pub(super) fn needs_history_replay(&self, info: &SessionInfo) -> bool {
        if info.mode != SessionMode::Structured
            || !info.tool.has_process()
            || info.tool == ToolKind::Shell
            || info.external_id.is_none()
        {
            return false;
        }
        if info.last_seq == 0 {
            return true;
        }
        let settings = self.settings.read().unwrap().clone();
        let replay_when_empty = self
            .agents
            .resolve_session(info, &settings)
            .and_then(|a| a.history().map(|h| h.needs_replay_when_empty()))
            .unwrap_or(true);
        replay_when_empty && self.store.count_user_messages(&info.id).is_ok_and(|n| n == 0)
    }

    /// Switch between chat mode and terminal mode, continuing the same tool session.
    /// To terminal: record how many user messages the tool session already has, and resume in the tool's interactive UI;
    /// back to chat: import only what was said in the terminal (Claude / Codex read the tool log; Cursor / Kiro replay and skip the earlier part)
    pub async fn set_mode(self: &Arc<Self>, id: &str, mode: SessionMode) -> Result<()> {
        let rt = self.get(id)?;
        let (info_mode, _mode_guard) = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            if rt.clearing.load(Ordering::Acquire) {
                return Err(AppError::busy("session.clearing", "Session is clearing, please wait").into());
            }
            if rt.worktree_busy.load(Ordering::Acquire) {
                return Err(AppError::busy("session.enteringWorktree", "Session is moving to a worktree, please wait").into());
            }
            if rt
                .transitioning
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(AppError::busy("session.switchingMode", "Session is switching mode, please wait").into());
            }
            let guard = FlagGuard(&rt.transitioning);
            let info = rt.info.lock().unwrap().clone();
            if info.tool == ToolKind::Shell || info.parent_id.is_some() {
                return Err(AppError::unsupported("session.shellNoChatMode", "Plain terminal sessions do not have a chat mode").into());
            }
            if !info.tool.has_process() {
                return Err(AppError::unsupported("session.filesNoModeSwitch", "Files sessions cannot switch mode").into());
            }
            let settings = self.settings.read().unwrap().clone();
            if mode == SessionMode::Terminal
                && !self
                    .agents
                    .resolve_session(&info, &settings)
                    .is_some_and(|a| a.capabilities(&settings).terminal)
            {
                return Err(AppError::unsupported(
                    "acp.terminalUnsupported",
                    "This agent supports chat mode only",
                )
                .into());
            }
            if info.mode == mode {
                return Ok(());
            }
            rt.turn.lock().unwrap().resume_token += 1;
            (info.mode, guard)
        };
        self.revoke_desktop(id);
        // Automatic continue only works in chat mode
        self.cancel_resume(id, "mode");
        self.clear_auto_resume_paused(id);
        // Codex / Cursor / Kiro in the terminal that haven't recorded a tool session id yet: look it up in the tool history first
        self.guess_terminal_session(id).await;
        // End the current process. Invalidate the generation first so the old process's exit status and code aren't recorded on the session
        let old = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let old = rt.proc.lock().unwrap().invalidate();
            if let Some(tx) = &old {
                let _ = tx.send(AdapterCmd::Kill);
            }
            old
        };
        if info_mode == SessionMode::Terminal {
            // Switched away by the user: the program in tmux ends too; continue once it has exited
            if !crate::tmux::kill_and_wait(&crate::tmux::session_name(id)).await {
                // No tmux: the adapter kills the process on Kill directly; leave a little time to wrap up
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        } else if let Some(tx) = old {
            // Wait for the chat-mode tool process to exit, so two processes don't write the same tool session at once
            for _ in 0..40 {
                if tx.is_closed() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        let hub = self.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || hub.finish_set_mode(&id, mode)).await?
    }

    fn finish_set_mode(self: &Arc<Self>, id: &str, mode: SessionMode) -> Result<()> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let cur = rt.info.lock().unwrap().clone();
        let settings = self.settings.read().unwrap().clone();
        let agent = self.agents.resolve_session(&cur, &settings);
        let hist = agent.as_ref().and_then(|a| a.history());
        let offline = hist.is_some_and(|h| h.offline_readable_on_mode_switch());
        let history = |ext: &Option<String>| {
            ext.as_deref()
                .and_then(|e| hist.and_then(|h| h.read_offline(e, None).ok()))
        };
        let mut import = vec![];
        let mut skip = 0;
        let mut synced_users = cur.synced_users;
        let mut next_external_id = cur.external_id.clone();
        if mode == SessionMode::Terminal {
            let users = if offline {
                history(&next_external_id).map(|evs| count_users(&evs)).unwrap_or(0)
            } else {
                self.store.count_user_messages(id)? as usize
            };
            synced_users = Some(users as u32);
            // A session where nothing was said may have no record on the agent side, and resume would fail;
            // pinned-id agents handle it via --session-id in prepare_launch.
            if users == 0 && !offline {
                next_external_id = None;
            }
        } else {
            skip = synced_users.take().unwrap_or(0) as usize;
            let data_dir = cur
                .agent_id()
                .and_then(|aid| self.accounts.resolve(&aid, cur.account_id.as_deref()))
                .and_then(|r| r.data_dir);
            let pins_id = agent
                .as_ref()
                .and_then(|a| a.terminal())
                .is_some_and(|t| t.pins_session_id());
            if pins_id
                && next_external_id
                    .as_deref()
                    .is_some_and(|e| hist.is_some_and(|h| !h.session_exists(e, data_dir.as_deref())))
            {
                // Opened in terminal mode but nothing was said, so there is no session to continue.
                next_external_id = None;
            }
            if offline {
                import = history(&next_external_id).map(|evs| after_users(evs, skip)).unwrap_or_default();
            }
        }
        if let (Some(h), Some(ext)) = (hist, &next_external_id) {
            if let Err(e) = h.on_mode_switch(ext, &cur.cwd, mode == SessionMode::Terminal) {
                crate::warn!(
                    "failed to migrate {} session {ext} to {} mode: {e}",
                    cur.session_kind_str(),
                    if mode == SessionMode::Terminal { "terminal" } else { "chat" }
                );
            }
        }
        let (info, stale_ref) = {
            let settings_now = self.settings.read().unwrap().clone();
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let info = {
                let mut i = rt.info.lock().unwrap();
                let allowed_modes = self
                    .agents
                    .resolve_session(&i, &settings_now)
                    .map(|a| a.permission_modes(mode))
                    .unwrap_or(&[]);
                i.external_id = next_external_id;
                i.synced_users = synced_users;
                i.mode = mode;
                i.permission_mode = i
                    .permission_mode
                    .clone()
                    .filter(|m| allowed_modes.contains(&m.as_str()));
                // Mark it exited, so launch is sure to broadcast the new session info when it reports Starting
                i.status = SessionStatus::Exited;
                i.pending_permissions = 0;
                i.queued.clear();
                i.queue_paused = None;
                i.restart_interrupted = false;
                i.background_tasks.clear();
                i.pending = None;
                i.turn = None;
                i.clone()
            };
            let stale_ref = rt.reset_runtime_state(ResetKind::ModeSwitch);
            let _ = self.store.save_queue(id, "[]");
            self.store.save_session(&info)?;
            self.broadcast_updated(&info);
            (info, stale_ref)
        };
        if let Some(r) = stale_ref {
            crate::gitops::delete_ref(&info.cwd, &r);
        }
        drop(_delivery);

        let (key, text) = if mode == SessionMode::Terminal {
            ("session.switchedToTerminal", "Switched to terminal mode")
        } else {
            ("session.switchedToChat", "Switched to chat mode")
        };
        self.emit(id, 0, EventBody::system_coded(ErrorDetail::new(key), text));
        for ev in import {
            self.emit(id, 0, ev);
        }
        // Cursor / Kiro can't read history offline; have the tool replay via session/load and skip what's already in the chat
        let replay = mode == SessionMode::Structured && !offline && info.external_id.is_some();
        let mut spec = self.spec_for(&info, replay, 120, 32)?;
        spec.replay_skip = skip;
        // In terminal mode, start_when_sized waits for the frontend to report its size before starting the process
        self.launch(&rt, spec)
    }

    /// The last background task (or adapter wakeup watch) ended: a deferred worktree migration or restart held back for it
    /// (permission mode or account switch) runs now if the session is idle; a running turn does it at its end (`after_turn`)
    fn restart_when_settled(self: &Arc<Self>, sid: &str, gen: u64) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        let settled = {
            let i = rt.info.lock().unwrap();
            i.status == SessionStatus::Idle
                && i.background_tasks.is_empty()
                && !rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
        };
        if !settled {
            return;
        }
        self.collab.on_turn_settled(
            self,
            sid,
            None,
            !rt.queue.lock().unwrap().is_empty(),
            false,
        );
        if let Some(req) = rt.turn.lock().unwrap().pending_enter_worktree.take() {
            self.run_deferred_enter_worktree(sid, &rt, req, false);
            return;
        }
        if !std::mem::take(&mut rt.proc.lock().unwrap().restart_pending) {
            return;
        }
        let (hub, sid) = (self.clone(), sid.to_string());
        // Run off the adapter task and off the tokio async worker thread (relaunch calls blocking spec_for/spawn),
        // re-verifying settled state under delivery_lock so a newly started turn is never killed mid-flight.
        tokio::task::spawn_blocking(move || {
            let err = {
                let _delivery = rt.delivery_lock.lock().unwrap();
                let still_settled = !rt.deleted.load(Ordering::Acquire) && {
                    let i = rt.info.lock().unwrap();
                    i.status == SessionStatus::Idle
                        && i.background_tasks.is_empty()
                        && !rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
                };
                if hub.alive(&sid, gen).is_none() {
                    return;
                }
                if !still_settled {
                    if !rt.deleted.load(Ordering::Acquire) {
                        rt.proc.lock().unwrap().restart_pending = true;
                    }
                    return;
                }
                if let Err(e) = hub.relaunch(&rt) {
                    rt.proc.lock().unwrap().restart_pending = true;
                    let detail = ErrorDetail::new("session.restartFailed")
                        .param_cause("cause", error_detail_of(&e), e.to_string());
                    hub.emit(&sid, 0, EventBody::error_coded(detail, format!("Failed to restart session: {e}")));
                    return;
                }
                if rt.deleted.load(Ordering::Acquire) || rt.busy_transition_error().is_some() {
                    return;
                }
                hub.dispatch_next_queued_locked(&rt, false, false)
            };
            if let Some(e) = err {
                let detail = ErrorDetail::new("session.sendQueuedFailed")
                    .param_cause("cause", error_detail_of(&e), e.to_string());
                hub.emit(&sid, 0, EventBody::error_coded(detail, format!("Failed to send queued message: {e}")));
            }
        });
    }

    /// End the current process and start it again with the session's current settings (continuing the same tool session)
    fn relaunch(self: &Arc<Self>, rt: &Arc<SessionRt>) -> Result<()> {
        let info = rt.info.lock().unwrap().clone();
        // Refresh a deferred Level-2 account handoff digest right before relaunch so events produced after the switch aren't missed
        if info.external_id.is_none() && info.mode == SessionMode::Structured {
            let needs_refresh = rt
                .turn
                .lock()
                .unwrap()
                .pending_handoff
                .as_deref()
                .is_some_and(|h| h.starts_with("<yi-account-handoff>"));
            if needs_refresh {
                if let Some(fresh) = self.handoff_digest(&info.id) {
                    rt.turn.lock().unwrap().pending_handoff = Some(fresh);
                }
            }
        }
        let spec = self.spec_for(&info, false, 120, 32)?;
        rt.watch_active.store(false, std::sync::atomic::Ordering::Relaxed);
        let old = {
            let mut proc = rt.proc.lock().unwrap();
            if proc.running_tx().is_some() {
                // Retire the old generation first: its exit would otherwise show "process ended" before the new process starts
                proc.retire_cmd()
            } else {
                None
            }
        };
        if let Some(tx) = old {
            let _ = tx.send(AdapterCmd::Kill);
            if spec.resume.is_some() {
                // Wait briefly for the previous process to exit before respawning on the same
                // native session (`external_id`) so two processes do not race on native session locks.
                for _ in 0..60 {
                    if tx.is_closed() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
        self.launch(rt, spec)
    }

    pub fn interrupt(&self, id: &str) -> Result<()> {
        let _ = self.desktop.change(id, "pause");
        self.desktop.cancel_pending_confirms(self, id);
        let _ = self.browsers.change(id, "pause");
        let rt = self.get(id)?;
        let tx = self.running_tx(&rt).ok_or_else(|| AppError::i18n("session.notRunning", "Session is not running"))?;
        rt.turn.lock().unwrap().interrupted = true;
        tx.send(AdapterCmd::Interrupt)
            .map_err(|_| AppError::i18n("session.ended", "Session has ended").into())
    }

    /// Switch permission mode: recorded on the session (kept on resume), and the tool switches right away if running
    pub fn set_permission_mode(self: &Arc<Self>, id: &str, mode: &str) -> Result<()> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        let info = {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let settings_now = self.settings.read().unwrap().clone();
            let info = {
                let mut i = rt.info.lock().unwrap();
                if i.mode == SessionMode::Terminal {
                    return Err(AppError::unsupported(
                        "perm.terminalLockedAtStart",
                        "Approval mode in terminal mode is fixed at startup; start a new session to change it",
                    )
                    .into());
                }
                let allowed_modes = self
                    .agents
                    .resolve_session(&i, &settings_now)
                    .map(|a| a.permission_modes(i.mode))
                    .unwrap_or(&[]);
                if !allowed_modes.contains(&mode) {
                    let label = i.session_kind_str();
                    return Err(AppError::unsupported(
                        "perm.modeUnsupported",
                        format!("{label} does not support approval mode: {mode}"),
                    )
                    .param("tool", label.as_str())
                    .param("agent", label.as_str())
                    .param("mode", mode)
                    .into());
                }
                i.permission_mode = Some(mode.to_string());
                i.clone()
            };
            self.store.save_session(&info)?;
            self.broadcast_updated(&info);
            info
        };
        let Some(tx) = self.running_tx(&rt) else {
            return Ok(());
        };
        let launched = rt.proc.lock().unwrap().launched_mode.clone();
        let settings = self.settings.read().unwrap().clone();
        let restart = self
            .agents
            .resolve_session(&info, &settings)
            .is_some_and(|a| a.requires_restart_on_perm_change(&launched, mode, &settings));
        if restart {
            let busy = matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                || (info.status == SessionStatus::Starting
                    && info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                || !info.background_tasks.is_empty()
                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed);
            if busy {
                rt.proc.lock().unwrap().restart_pending = true;
            } else {
                self.relaunch(&rt)?;
            }
            return Ok(());
        }
        rt.proc.lock().unwrap().restart_pending = false;
        let _ = tx.send(AdapterCmd::SetPermissionMode(mode.to_string()));
        Ok(())
    }

    /// Global search: messages whose text contains all query terms, with session metadata and snippet
    pub fn search(&self, q: &str, limit: usize) -> Result<Value> {
        self.search_with_role(q, SearchMessageRole::All, limit)
    }

    /// Global message search with optional role filtering (`all` / `user` / `assistant`)
    pub fn search_with_role(&self, q: &str, role: SearchMessageRole, limit: usize) -> Result<Value> {
        let tokens = crate::store::tokenize_search_query(q);
        if tokens.is_empty() {
            return Ok(json!([]));
        }
        let hits = self.store.search_messages(q, role, limit)?;
        let sessions = self.sessions.lock().unwrap();
        let out: Vec<Value> = hits
            .into_iter()
            .filter_map(|(sid, seq, ts, body)| {
                let rt = sessions.get(&sid)?;
                let info = rt.info.lock().unwrap();
                if info.parent_id.is_some() {
                    return None;
                }
                let (kind, text) = match &body {
                    EventBody::UserMessage { text, .. } => ("user", text.as_str()),
                    EventBody::AssistantText { text, .. } => ("assistant", text.as_str()),
                    _ => return None,
                };
                let mut hit = json!({
                    "sessionId": sid, "seq": seq, "ts": ts, "kind": kind,
                    "title": info.title, "agent": info.session_kind_str(), "tool": info.tool, "cwd": info.cwd,
                    "snippet": around_tokens(text, &tokens, 45, 75),
                });
                if let Some(obj) = hit.as_object_mut() {
                    if let Some(ref acp_id) = info.acp_agent_id {
                        obj.insert("acpAgentId".into(), json!(acp_id));
                    }
                    if let Some(ref acp_name) = info.acp_agent_name {
                        obj.insert("acpAgentName".into(), json!(acp_name));
                    }
                }
                Some(hit)
            })
            .collect();
        Ok(json!(out))
    }

    /// Session-level search over cleaned user messages: at most one (latest) hit per distinct session,
    /// ordered by latest matching message timestamp descending.
    pub fn search_sessions(
        &self,
        q: &str,
        scope: SearchSessionScope,
        limit: usize,
    ) -> Result<Vec<SessionSearchHit>> {
        let tokens = crate::store::tokenize_search_query(q);
        if tokens.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let hits = self.store.search_user_message_sessions(q, scope, limit)?;
        let sessions = self.sessions.lock().unwrap();
        let out = hits
            .into_iter()
            .filter_map(|(sid, seq, ts, text, match_count)| {
                let rt = sessions.get(&sid)?;
                let info = rt.info.lock().unwrap();
                if info.parent_id.is_some() || info.workspace_dir.is_some() || info.side_chat {
                    return None;
                }
                match scope {
                    SearchSessionScope::Host => {
                        if info.bot.is_some() {
                            return None;
                        }
                    }
                    SearchSessionScope::All => {
                        if info.bot.as_ref().is_some_and(|b| b.role == "task") {
                            return None;
                        }
                    }
                }
                Some(SessionSearchHit {
                    session_id: sid,
                    seq,
                    ts,
                    snippet: around_tokens(&text, &tokens, 14, 52),
                    match_count,
                })
            })
            .collect();
        Ok(out)
    }

    /// Search messages across an explicit set of readable `session_ids` (including side chats and review chats).
    pub fn search_in_sessions(&self, session_ids: &[String], q: &str, limit: usize) -> Result<Vec<Value>> {
        let hits = self.store.search_in_sessions(session_ids, q, limit)?;
        let sessions = self.sessions.lock().unwrap();
        let out: Vec<Value> = hits
            .into_iter()
            .filter_map(|(sid, seq, ts, body)| {
                let rt = sessions.get(&sid)?;
                let info = rt.info.lock().unwrap();
                let (kind, text) = match &body {
                    EventBody::UserMessage { text, .. } => ("user", text.as_str()),
                    EventBody::AssistantText { text, .. } => ("assistant", text.as_str()),
                    _ => return None,
                };
                let mut hit = json!({
                    "sessionId": sid, "seq": seq, "ts": ts, "kind": kind,
                    "title": info.title, "agent": info.session_kind_str(), "tool": info.tool, "cwd": info.cwd,
                    "parentId": info.parent_id, "sideChat": info.side_chat,
                    "snippet": around(text, q, 60),
                });
                if let Some(obj) = hit.as_object_mut() {
                    if let Some(ref acp_id) = info.acp_agent_id {
                        obj.insert("acpAgentId".into(), json!(acp_id));
                    }
                    if let Some(ref acp_name) = info.acp_agent_name {
                        obj.insert("acpAgentName".into(), json!(acp_name));
                    }
                }
                Some(hit)
            })
            .collect();
        Ok(out)
    }

    pub fn pin(&self, id: &str, pinned: bool) -> Result<()> {
        let rt = self.get(id)?;
        self.persist_info(&rt, |i| {
            i.pinned = pinned;
            true
        })?;
        // Remove unpinned sessions from the pinned order list so a later re-pin lands at the top,
        // while keeping their slot in `groups` / `browsers` intact so unpinning restores their workspace position.
        if !pinned {
            let _guard = self.sidebar_order_write.lock().unwrap();
            let mut cur = self.store.load_sidebar_order()?;
            let before = cur.pinned.len();
            cur.pinned.retain(|x| x != id);
            if cur.pinned.len() != before {
                cur.rev = cur.rev.saturating_add(1);
                self.store.save_sidebar_order(&cur)?;
                self.broadcast_sidebar_order(&cur);
            }
        }
        Ok(())
    }

    pub fn get_sidebar_order(&self) -> Result<SidebarOrder> {
        self.store.load_sidebar_order()
    }

    pub fn set_sidebar_order(&self, params: SidebarOrderSetParams) -> Result<SidebarOrder> {
        const MAX_IDS: usize = 5000;
        let _guard = self.sidebar_order_write.lock().unwrap();
        let mut cur = self.store.load_sidebar_order()?;
        if let Some(exp) = params.expected_rev {
            if exp != cur.rev {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "sidebar.orderConflict",
                    format!("Sidebar order changed on another device (expected rev {exp}, current rev {})", cur.rev),
                )
                .param("expectedRev", exp)
                .param("currentRev", cur.rev)
                .into());
            }
        }

        let dedup = |ids: Vec<String>| -> Vec<String> {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for raw in ids {
                let id = raw.trim();
                if id.is_empty() || !seen.insert(id.to_string()) {
                    continue;
                }
                out.push(id.to_string());
                if out.len() >= MAX_IDS {
                    break;
                }
            }
            out
        };

        let dedup_dirs = |dirs: Vec<String>| -> Vec<String> {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for raw in dirs {
                let key = norm_dir_key(&raw);
                if key.is_empty() || !seen.insert(key.clone()) {
                    continue;
                }
                out.push(key);
                if out.len() >= MAX_IDS {
                    break;
                }
            }
            out
        };

        match params.scope {
            SidebarOrderScope::Pinned => {
                if params.reset {
                    cur.pinned.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for pinned sidebar order update",
                        )
                    })?;
                    cur.pinned = dedup(ids);
                }
            }
            SidebarOrderScope::Dirs => {
                if params.reset {
                    cur.dirs.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for directory sidebar order update",
                        )
                    })?;
                    cur.dirs = dedup_dirs(ids);
                }
            }
            SidebarOrderScope::Browsers => {
                if params.reset {
                    cur.browsers.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for browser sidebar order update",
                        )
                    })?;
                    cur.browsers = dedup(ids);
                }
            }
            SidebarOrderScope::Dir => {
                let raw_dir = params.dir.as_deref().unwrap_or("");
                let key = norm_dir_key(raw_dir);
                if key.is_empty() {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "sidebar.invalidOrderDir",
                        "Directory path is required for dir sidebar order update",
                    )
                    .into());
                }
                if params.reset {
                    cur.groups.remove(&key);
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for directory session order update",
                        )
                    })?;
                    let cleaned = dedup(ids);
                    if cleaned.is_empty() {
                        cur.groups.remove(&key);
                    } else {
                        cur.groups.insert(key, cleaned);
                    }
                }
            }
            SidebarOrderScope::Flat => {
                if params.reset {
                    cur.flat.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for flat sidebar order update",
                        )
                    })?;
                    cur.flat = dedup(ids);
                }
            }
            SidebarOrderScope::All => {
                if params.reset {
                    cur.pinned.clear();
                    cur.dirs.clear();
                    cur.browsers.clear();
                    cur.flat.clear();
                    cur.groups.clear();
                } else {
                    let incoming = params.order.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing order payload for full sidebar order update",
                        )
                    })?;
                    cur.pinned = dedup(incoming.pinned);
                    cur.dirs = dedup_dirs(incoming.dirs);
                    cur.browsers = dedup(incoming.browsers);
                    cur.flat = dedup(incoming.flat);
                    cur.groups.clear();
                    for (raw_dir, ids) in incoming.groups {
                        let key = norm_dir_key(&raw_dir);
                        if key.is_empty() {
                            continue;
                        }
                        let cleaned = dedup(ids);
                        if !cleaned.is_empty() {
                            cur.groups.insert(key, cleaned);
                        }
                    }
                }
            }
        }

        // Lazily prune deleted sessions and empty directories while preserving pinned sessions
        // inside their original `groups[dir]`, `browsers`, and `flat` lists so unpinning restores their slot.
        let mut live_all: HashSet<String> = HashSet::new();
        let mut live_pinned: HashSet<String> = HashSet::new();
        let mut live_browsers: HashSet<String> = HashSet::new();
        let mut live_dir_by_sid: HashMap<String, String> = HashMap::new();
        let mut live_dirs: HashSet<String> = HashSet::new();
        {
            let map = self.sessions.lock().unwrap();
            for rt in map.values() {
                let info = rt.info.lock().unwrap();
                if info.parent_id.is_some()
                    || info.workspace_dir.is_some()
                    || info.bot.is_some()
                    || info.side_chat
                {
                    continue;
                }
                live_all.insert(info.id.clone());
                if info.pinned {
                    live_pinned.insert(info.id.clone());
                }
                if info.tool == ToolKind::Browser {
                    live_browsers.insert(info.id.clone());
                } else {
                    let dir = session_project_dir_key(&info);
                    if !dir.is_empty() {
                        live_dirs.insert(dir.clone());
                        live_dir_by_sid.insert(info.id.clone(), dir);
                    }
                }
            }
        }
        cur.pinned.retain(|id| live_pinned.contains(id));
        cur.browsers.retain(|id| live_browsers.contains(id));
        cur.flat.retain(|id| live_all.contains(id));
        cur.dirs.retain(|d| live_dirs.contains(d));
        cur.groups.retain(|dir, ids| {
            if !live_dirs.contains(dir) {
                return false;
            }
            ids.retain(|id| live_dir_by_sid.get(id).is_some_and(|d| d == dir));
            !ids.is_empty()
        });

        cur.rev = cur.rev.saturating_add(1);
        self.store.save_sidebar_order(&cur)?;
        self.broadcast_sidebar_order(&cur);
        Ok(cur)
    }

    fn broadcast_sidebar_order(&self, order: &SidebarOrder) {
        if let Ok(params) = serde_json::to_value(order) {
            let _ = self.bus.send(Arc::new(Outbound {
                session_id: None,
                method: methods::EV_SIDEBAR_ORDER_UPDATED,
                params,
            }));
        }
    }

    fn is_skill_invocation(&self, rt: &Arc<SessionRt>, info: &SessionInfo, text: &str) -> bool {
        let Some(tok) = text.trim_start().split_whitespace().next() else {
            return false;
        };
        let Some(name) = tok.strip_prefix('/').filter(|s| !s.is_empty()) else {
            return false;
        };
        let agent_key = session_command_agent_key(info);
        let eff_acc = info
            .agent_id()
            .map(|aid| self.agent_model_scope(&aid, info.account_id.as_deref()))
            .unwrap_or_else(|| self.model_scope(info.tool, info.account_id.as_deref(), info.acp_agent_id.as_deref()));
        let expected_key = command_cache_key(&agent_key, &info.cwd, eff_acc.as_deref());
        let live_cmds = {
            let proc = rt.proc.lock().unwrap();
            if proc.commands_key.as_deref() == Some(expected_key.as_str()) {
                proc.commands.clone()
            } else {
                vec![]
            }
        };
        let cmds = if !live_cmds.is_empty() {
            live_cmds
        } else {
            self.cached_commands(&agent_key, &info.cwd, eff_acc.as_deref())
                .unwrap_or_default()
        };
        if let Some(entry) = cmds.iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
            return entry.kind.as_deref() == Some("skill");
        }
        let settings = self.settings.read().unwrap().clone();
        let Some(agent) = self.agents.resolve_session(info, &settings) else {
            return false;
        };
        let Some(skills) = agent.skills() else {
            return false;
        };
        let cfg_dir = skills.skill_config_dir(&self.accounts, eff_acc.as_deref());
        skills
            .scan_local_skills(Path::new(&info.cwd), cfg_dir.as_deref(), self.accounts.home_dir())
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(name))
    }

    fn resolve_session_commands(&self, id: &str) -> Result<CommandLookup> {
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        let agent_key = session_command_agent_key(&info);
        let mode = info.mode;
        let cwd = info.cwd.clone();
        let eff_acc = info
            .agent_id()
            .map(|aid| self.agent_model_scope(&aid, info.account_id.as_deref()))
            .unwrap_or_else(|| self.model_scope(info.tool, info.account_id.as_deref(), info.acp_agent_id.as_deref()));
        let expected_key = command_cache_key(&agent_key, &cwd, eff_acc.as_deref());
        let (c, is_running) = {
            let proc = rt.proc.lock().unwrap();
            let running = proc.running_tx().is_some();
            let cmds = if proc.commands_key.as_deref() == Some(expected_key.as_str()) {
                proc.commands.clone()
            } else {
                vec![]
            };
            (cmds, running)
        };
        if !c.is_empty() {
            return Ok(CommandLookup::Ready(c));
        }
        if let Some(cached) = self.cached_commands(&agent_key, &cwd, eff_acc.as_deref()) {
            return Ok(CommandLookup::Ready(cached));
        }
        if mode != SessionMode::Structured {
            return Ok(CommandLookup::Ready(vec![]));
        }
        let settings = self.settings.read().unwrap().clone();
        let Some(agent) = self.agents.resolve_session(&info, &settings) else {
            return Ok(CommandLookup::Ready(vec![]));
        };
        if !is_running && agent.probe().is_some_and(|p| p.has_cold_commands_probe()) {
            return Ok(CommandLookup::NeedsProbe {
                agent_id: agent.id().clone(),
                cwd,
                account_id: eff_acc,
            });
        }
        let mut base = self
            .store
            .load_tool_commands(&agent_key)
            .unwrap_or_default();
        if base.is_empty() {
            base = agent.default_slash_commands();
        }
        if let Some(skills) = agent.skills() {
            let cfg_dir = skills.skill_config_dir(&self.accounts, eff_acc.as_deref());
            let local = skills.scan_local_skills(
                Path::new(&cwd),
                cfg_dir.as_deref(),
                self.accounts.home_dir(),
            );
            return Ok(CommandLookup::Ready(crate::skills::merge_cold_commands(
                base, &local,
            )));
        }
        Ok(CommandLookup::Ready(base))
    }

    /// Slash commands: those the agent reported on this start, otherwise cached / default commands.
    #[allow(dead_code)]
    pub fn session_commands(&self, id: &str) -> Result<Vec<SlashCommand>> {
        match self.resolve_session_commands(id)? {
            CommandLookup::Ready(cmds) => Ok(cmds),
            CommandLookup::NeedsProbe { agent_id, .. } => {
                let settings = self.settings.read().unwrap().clone();
                Ok(self
                    .agents
                    .resolve(&agent_id, &settings)
                    .map(|a| a.default_slash_commands())
                    .unwrap_or_default())
            }
        }
    }

    /// Async slash commands + skills query: invokes `AgentProbe::probe_cold_commands` once on demand
    /// for stopped/cold sessions without a cache.
    pub async fn session_commands_async(self: &Arc<Self>, id: &str) -> Result<Vec<SlashCommand>> {
        let (agent_id, cwd, account_id) = match self.resolve_session_commands(id)? {
            CommandLookup::Ready(cmds) => return Ok(cmds),
            CommandLookup::NeedsProbe {
                agent_id,
                cwd,
                account_id,
            } => (agent_id, cwd, account_id),
        };
        let key = command_cache_key(agent_id.as_str(), &cwd, account_id.as_deref());
        let hub = Arc::clone(self);
        let cache_key = key.clone();
        let probe_agent_id = agent_id.clone();
        match self
            .command_flights
            .run(key, move || async move {
                if let Some(cached) = hub.cached_commands(probe_agent_id.as_str(), &cwd, account_id.as_deref()) {
                    return Ok(cached);
                }
                let settings = hub.settings.read().unwrap().clone();
                let Some(agent) = hub.agents.resolve(&probe_agent_id, &settings) else {
                    return Ok(vec![]);
                };
                let Some(fut) = agent
                    .probe()
                    .and_then(|p| p.probe_cold_commands(&hub, &cwd, account_id.as_deref()))
                else {
                    return Ok(agent.default_slash_commands());
                };
                let merged = fut.await?;
                let filtered = crate::skills::filter_cacheable_builtin_commands(&merged);
                if !filtered.is_empty() {
                    let _ = hub.store.save_tool_commands(
                        probe_agent_id.as_str(),
                        &filtered,
                        crate::store::CommandCacheSource::Probe,
                    );
                }
                hub.tool_commands.lock().unwrap().insert(cache_key, merged.clone());
                Ok(merged)
            })
            .await
        {
            Ok(cmds) => Ok(cmds),
            Err(e) => {
                crate::warn!(
                    "failed to probe {} skill list on cold session: {e}",
                    agent_id.as_str()
                );
                let settings = self.settings.read().unwrap().clone();
                Ok(self
                    .agents
                    .resolve(&agent_id, &settings)
                    .map(|a| a.default_slash_commands())
                    .unwrap_or_default())
            }
        }
    }

    pub(super) fn cached_commands(
        &self,
        agent_key: &str,
        cwd: &str,
        effective_account: Option<&str>,
    ) -> Option<Vec<SlashCommand>> {
        let key = command_cache_key(agent_key, cwd, effective_account);
        self.tool_commands
            .lock()
            .unwrap()
            .get(&key)
            .filter(|c| !c.is_empty())
            .cloned()
    }

    /// Persist authoritative built-in slash commands captured by a clean `probe_dir()` probe.
    /// Classifies commands first so user-scope `SKILL.md` entries present on the host are filtered
    /// out before storing agent-wide built-in commands + bundled system skills.
    pub(crate) fn save_probed_tool_commands(
        &self,
        agent_id: &AgentId,
        raw_cmds: &[SlashCommand],
        account: Option<&str>,
    ) {
        if raw_cmds.is_empty() {
            return;
        }
        let mut cmds = raw_cmds.to_vec();
        let settings = self.settings.read().unwrap().clone();
        if let Some(agent) = self.agents.resolve(agent_id, &settings) {
            if let Some(skills) = agent.skills() {
                let cfg_dir = skills.skill_config_dir(&self.accounts, account);
                skills.classify_commands(
                    &mut cmds,
                    &crate::probe::probe_dir(),
                    cfg_dir.as_deref(),
                    self.accounts.home_dir(),
                );
            }
        }
        let filtered = crate::skills::filter_cacheable_builtin_commands(&cmds);
        if !filtered.is_empty() {
            let _ = self.store.save_tool_commands(
                agent_id.as_str(),
                &filtered,
                crate::store::CommandCacheSource::Probe,
            );
        }
    }

    /// Clear persisted, in-memory, and stopped-session cached slash commands for `agent_key`
    /// (called after CLI upgrades or custom ACP command/args changes/deletion).
    pub(crate) fn invalidate_tool_commands(&self, agent_key: &str) {
        let _ = self.store.delete_tool_commands(agent_key);
        let prefix = format!("{agent_key}|");
        self.tool_commands
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        let sessions: Vec<Arc<SessionRt>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        for rt in sessions {
            let mut proc = rt.proc.lock().unwrap();
            if proc.running_tx().is_none()
                && proc
                    .commands_key
                    .as_deref()
                    .is_some_and(|k| k.starts_with(&prefix))
            {
                proc.clear_commands();
            }
        }
    }
}

type CommandFlightRx = watch::Receiver<Option<std::result::Result<Vec<SlashCommand>, String>>>;

#[derive(Default)]
pub(super) struct CommandFlights {
    map: Mutex<HashMap<String, CommandFlightRx>>,
}

struct CommandFlightGuard {
    flights: Arc<CommandFlights>,
    key: String,
}

impl Drop for CommandFlightGuard {
    fn drop(&mut self) {
        self.flights.map.lock().unwrap().remove(&self.key);
    }
}

impl CommandFlights {
    /// Deduplicate concurrent cold-session probes for the same `(tool, cwd, account_id)` key.
    /// Runs `work` in a spawned task so cancelling one caller does not abort other waiters.
    pub(super) async fn run<F, Fut>(self: &Arc<Self>, key: String, work: F) -> Result<Vec<SlashCommand>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<SlashCommand>>> + Send + 'static,
    {
        let mut rx = {
            let mut map = self.map.lock().unwrap();
            if let Some(existing) = map.get(&key) {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(key.clone(), rx.clone());
                let guard = CommandFlightGuard {
                    flights: Arc::clone(self),
                    key,
                };
                drop(map);
                let fut = work();
                tokio::spawn(async move {
                    let guard = guard;
                    let res = fut.await.map_err(|e| e.to_string());
                    drop(guard);
                    let _ = tx.send(Some(res));
                });
                rx
            }
        };
        loop {
            if let Some(res) = rx.borrow_and_update().clone() {
                return res.map_err(|msg| anyhow!("{msg}"));
            }
            if rx.changed().await.is_err() {
                if let Some(res) = rx.borrow_and_update().clone() {
                    return res.map_err(|msg| anyhow!("{msg}"));
                }
                return Err(AppError::i18n("session.skillQueryInterrupted", "Skill list query was interrupted").into());
            }
        }
    }
}

pub(super) fn session_command_agent_key(info: &SessionInfo) -> String {
    info.agent_id()
        .map(|id| id.as_str().to_string())
        .unwrap_or_else(|| info.session_kind_str())
}

pub(super) fn spec_command_agent_key(spec: &StartSpec) -> String {
    if let Some(aid) = &spec.agent {
        return aid.as_str().to_string();
    }
    if let Some(slug) = spec.acp_agent_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return format!("acp:{slug}");
    }
    spec.tool.as_str().to_string()
}

pub(super) fn command_cache_key(agent_key: &str, cwd: &str, account_id: Option<&str>) -> String {
    let mut norm = cwd.trim().trim_start_matches(r"\\?\").replace('\\', "/");
    while norm.len() > 1 && norm.ends_with('/') {
        norm.pop();
    }
    if cfg!(windows) || (norm.len() >= 2 && norm.as_bytes()[0].is_ascii_alphabetic() && norm.as_bytes()[1] == b':') {
        norm.make_ascii_lowercase();
    }
    format!("{agent_key}|{norm}|{}", account_id.unwrap_or(""))
}

enum CommandLookup {
    Ready(Vec<SlashCommand>),
    /// Structured session with no running process and no cached skill list yet for an agent supporting cold probe
    NeedsProbe {
        agent_id: AgentId,
        cwd: String,
        account_id: Option<String>,
    },
}

impl Hub {

    pub fn command(&self, id: &str, cmd: AdapterCmd) -> Result<()> {
        let rt = self.get(id)?;
        if let AdapterCmd::PtyResize { cols, rows } = &cmd {
            if *cols > 0 && *rows > 0 {
                rt.proc.lock().unwrap().term_size = Some((*cols, *rows));
            }
        }
        let tx = self.running_tx(&rt).ok_or_else(|| AppError::i18n("session.notRunning", "Session is not running"))?;
        tx.send(cmd)
            .map_err(|_| AppError::i18n("session.ended", "Session has ended").into())
    }

    /// After a daemon restart, reattach terminal sessions still alive in tmux
    pub fn reattach_terminals(self: &Arc<Self>) {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let ids: Vec<String> = list
            .into_iter()
            .filter_map(|rt| {
                let i = rt.info.lock().unwrap();
                (i.mode == SessionMode::Terminal || i.tool == ToolKind::Shell).then(|| i.id.clone())
            })
            .collect();
        for id in ids {
            if crate::tmux::alive(&crate::tmux::session_name(&id)) {
                crate::info!("attached to tmux terminal session {id}");
                if let Err(e) = self.resume(&id, 120, 32) {
                    crate::warn!("failed to attach terminal session {id}: {e}");
                }
            }
        }
    }

    /// Sessions with a tool process open in chat mode (terminal mode and shells don't count: they may contain programs the user started)
    fn live_structured(&self) -> Vec<(Arc<SessionRt>, SessionInfo)> {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        list.into_iter()
            .filter(|rt| self.running_tx(rt).is_some())
            .map(|rt| {
                let info = rt.info.lock().unwrap().clone();
                (rt, info)
            })
            .filter(|(_, i)| i.mode == SessionMode::Structured && i.tool != ToolKind::Shell)
            .collect()
    }

    /// Whether this process can be ended without losing anything: not replying, no queued messages, no background tasks.
    /// Idle ones need a tool session id (to reconnect later); errored ones lose nothing by ending;
    /// with `waiting`, those awaiting approval count too (the approval is voided and redone on the next message)
    fn releasable(rt: &SessionRt, info: &SessionInfo, waiting: bool) -> bool {
        let queue_empty = rt.queue.lock().unwrap().is_empty();
        if !queue_empty
            || !info.background_tasks.is_empty()
            || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        match info.status {
            SessionStatus::Idle => info.external_id.is_some() && rt.turn.lock().unwrap().pending.is_empty(),
            SessionStatus::Error => true,
            SessionStatus::WaitingPermission => waiting,
            _ => false,
        }
    }

    /// Before upgrading `agent_id`: count busy sessions and optionally release idle chat sessions.
    pub fn agent_in_use(
        &self,
        agent_id: &AgentId,
        release: bool,
    ) -> (usize, Vec<mpsc::UnboundedSender<AdapterCmd>>) {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let (mut busy, mut released) = (0, vec![]);
        for rt in list {
            let Some(tx) = self.running_tx(&rt) else { continue };
            let info = rt.info.lock().unwrap().clone();
            if info.agent_id().as_ref() != Some(agent_id) {
                continue;
            }
            if info.mode == SessionMode::Structured {
                if !Self::releasable(&rt, &info, false) {
                    busy += 1;
                } else if release {
                    crate::info!(
                        "stopping idle {} session {} process before upgrade",
                        agent_id.as_str(),
                        info.id
                    );
                    let _ = tx.send(AdapterCmd::Kill);
                    released.push(tx);
                }
            } else if cfg!(windows) {
                busy += 1;
            }
        }
        (busy, released)
    }

    /// Legacy wrapper around `agent_in_use` for built-in `ToolKind`.
    pub fn tool_in_use(&self, tool: ToolKind, release: bool) -> (usize, Vec<mpsc::UnboundedSender<AdapterCmd>>) {
        if let Some(id) = AgentId::from_tool_kind(tool, None) {
            return self.agent_in_use(&id, release);
        }
        (0, vec![])
    }

    /// End tool processes idle for too long (each takes about 100–250MB of memory); the session log and tool session id remain,
    /// and send restarts the original session automatically on the next message. Processes waiting too long for approval, or errored but not exited, are ended too
    pub fn release_idle(&self) {
        let minutes = self
            .settings
            .read()
            .unwrap()
            .idle_release_minutes
            .unwrap_or(yi_proto::DEFAULT_IDLE_RELEASE_MINUTES);
        if minutes == 0 {
            return;
        }
        let cutoff = crate::util::now_ms() - minutes as i64 * 60_000;
        for (rt, info) in self.live_structured() {
            if info.updated_at >= cutoff || !Self::releasable(&rt, &info, true) {
                continue;
            }
            if let Some(tx) = self.running_tx(&rt) {
                crate::info!("session {} idle for over {minutes} minutes; stopping tool process", info.id);
                let _ = tx.send(AdapterCmd::Kill);
            }
        }
    }

    /// Before starting a chat-mode tool process for `id`, make sure the number open at once stays within the limit:
    /// when over, end idle processes in order of least recent activity. If all are busy, go over for now and reclaim once they're idle
    fn make_room(&self, id: &str) {
        let max = self
            .settings
            .read()
            .unwrap()
            .max_live_processes
            .unwrap_or(yi_proto::DEFAULT_MAX_LIVE_PROCESSES) as usize;
        if max == 0 {
            return;
        }
        let live: Vec<_> = self.live_structured().into_iter().filter(|(_, i)| i.id != id).collect();
        let over = (live.len() + 1).saturating_sub(max);
        if over == 0 {
            return;
        }
        let mut idle: Vec<_> = live.into_iter().filter(|(rt, i)| Self::releasable(rt, i, false)).collect();
        idle.sort_by_key(|(_, i)| i.updated_at);
        for (rt, info) in idle.into_iter().take(over) {
            if let Some(tx) = self.running_tx(&rt) {
                crate::info!("tool process limit ({max}) reached; stopping least recently used session {}", info.id);
                let _ = tx.send(AdapterCmd::Kill);
            }
        }
    }

    pub fn kill(&self, id: &str) -> Result<()> {
        let rt = self.get(id)?;
        self.revoke_desktop(id);
        if let Some(tx) = self.running_tx(&rt) {
            let _ = tx.send(AdapterCmd::Kill);
        }
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.delete_with_opts(id, false)
    }

    pub fn delete_with_opts(&self, id: &str, delete_profile: bool) -> Result<()> {
        // The id comes from the client and is later used in ticket/upload paths and remove_dir_all: only handle sessions that really exist
        let rt = self.get(id)?;
        rt.deleted.store(true, Ordering::Release);
        rt.turn.lock().unwrap().resume_token += 1;
        // Retire `rt.proc` immediately after setting `deleted` so any concurrent `launch_inner`
        // either sees `deleted == true` under `rt.proc` or has its newly installed channel retired and killed.
        if let Some(tx) = rt.proc.lock().unwrap().retire_cmd() {
            let _ = tx.send(AdapterCmd::Kill);
        }
        self.revoke_desktop(id);
        self.memories.remove_session(id);
        self.session_mcp.remove_session(id);
        self.review_mcp.remove_session(id);
        self.console_mcp.remove_session(id);
        self.collab.on_session_deleted(self, id);
        let (bot_link, session_cwd, session_wt, session_collab, browser_meta) = {
            let i = rt.info.lock().unwrap();
            (
                i.bot.clone(),
                i.cwd.clone(),
                i.worktree.clone(),
                i.collab.clone(),
                i.browser.clone(),
            )
        };
        // First delete its terminals in the bottom terminal panel
        let snapshot: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let kids: Vec<String> = snapshot
            .into_iter()
            .filter_map(|rt| {
                let i = rt.info.lock().unwrap();
                (i.parent_id.as_deref() == Some(id)).then(|| i.id.clone())
            })
            .collect();
        for k in kids {
            let _ = self.delete(&k);
        }
        let _ = self.kill(id);
        // When the process isn't running (e.g. the daemon just restarted and hasn't reattached), the tmux session must be cleaned up too
        crate::tmux::kill(&crate::tmux::session_name(id));
        self.sessions.lock().unwrap().remove(id);
        self.bot_mcp.remove_session(id);
        self.clients.forget(id);
        {
            let _persist = rt.persist_lock.lock().unwrap();
            self.store.delete_session(id)?;
        }
        if safe_sid(id) {
            let _ = std::fs::remove_dir_all(uploads_dir(id));
            crate::gitops::delete_session_checkpoints(&session_cwd, id);
        }
        // Collaboration Worker worktrees are never auto-deleted on session/parent deletion;
        // explicit cleanup happens via `collab.cleanup` / `collab.close(cleanupWorktree=true)`.
        if session_collab.is_none() {
            if let Some(wt) = session_wt.filter(|w| !w.attached) {
                let wt_root = crate::gitops::worktree_root(&self.settings.read().unwrap());
                let wt_dir = crate::gitops::repo_root(Path::new(&session_cwd))
                    .unwrap_or_else(|| PathBuf::from(&session_cwd));
                let wt_canon = wt_dir.canonicalize().ok();
                let root_canon = wt_root.canonicalize().ok();
                let under_root = wt_canon
                    .as_ref()
                    .zip(root_canon.as_ref())
                    .is_some_and(|(d, r)| d.starts_with(r) && d != r);
                let others: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
                // Hidden workspace-shared bottom terminals must NOT block managed worktree cleanup or stay leaked
                // once the last real top-level or collab Worker session in that worktree is deleted.
                let other_cwds: Vec<String> = others
                    .into_iter()
                    .filter_map(|other| {
                        let oi = other.info.lock().unwrap();
                        if oi.workspace_dir.is_some() || (oi.parent_id.is_some() && oi.collab.is_none()) {
                            None
                        } else {
                            Some(oi.cwd.clone())
                        }
                    })
                    .collect();
                let still_in_use = wt_canon.as_ref().is_some_and(|d| {
                    other_cwds.iter().any(|oc| {
                        let op = crate::paths::expand(oc);
                        let oc_canon = op.canonicalize().unwrap_or(op);
                        oc_canon == *d || oc_canon.starts_with(d)
                    })
                });
                if under_root && !still_in_use {
                    let wt_remove_path = wt_dir.to_string_lossy().into_owned();
                    // Always clean up hidden shared terminals for this managed worktree once no chat/files session remains
                    self.delete_workspace_terminals(&wt_remove_path);
                    if crate::gitops::worktree_is_clean_and_merged(&session_cwd, &wt) {
                        crate::worktree_config::run_trusted_archive_hook_if_any(&wt.repo_root, &wt_remove_path, None);
                        if crate::gitops::worktree_remove(&wt_root, &wt_remove_path, true, true).is_err() {
                            std::thread::spawn(move || {
                                let _ = crate::gitops::worktree_remove_best_effort(&wt_root, &wt_remove_path, true, true);
                            });
                        }
                    }
                }
            }
        }
        if let Some(bot) = bot_link {
            let safe = |s: &str| !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            let same_dir = |a: &str, b: &std::path::Path| norm_cwd(a) == norm_cwd(&b.to_string_lossy());
            let remove_dir_with_retry = |target: std::path::PathBuf, parent_if_empty: Option<std::path::PathBuf>| {
                let try_rm = |t: &std::path::Path, p: Option<&std::path::Path>| -> bool {
                    let ok = !t.exists() || std::fs::remove_dir_all(t).is_ok();
                    if ok {
                        if let Some(parent) = p {
                            let _ = std::fs::remove_dir(parent);
                        }
                    }
                    ok
                };
                if !try_rm(&target, parent_if_empty.as_deref()) {
                    std::thread::spawn(move || {
                        for ms in [200u64, 500, 1000, 2000] {
                            std::thread::sleep(std::time::Duration::from_millis(ms));
                            if try_rm(&target, parent_if_empty.as_deref()) {
                                break;
                            }
                        }
                    });
                }
            };
            let cur = std::path::Path::new(&session_cwd);
            if bot.role == "task" {
                if let Some(tid) = bot.task_id.as_deref().filter(|t| safe(&bot.bot_id) && safe(t)) {
                    let p1 = crate::paths::expand(&format!("~/.yi-console/bots/{}/tasks/{tid}", bot.bot_id));
                    let p2 = crate::paths::base_dir().join("bots").join(&bot.bot_id).join("tasks").join(tid);
                    if same_dir(&session_cwd, &p1) || same_dir(&session_cwd, &p2) {
                        remove_dir_with_retry(cur.to_path_buf(), cur.parent().map(|p| p.to_path_buf()));
                    }
                }
            } else if bot.role == "bot" && safe(&bot.bot_id) {
                let p1 = crate::paths::expand(&format!("~/.yi-console/bots/{}", bot.bot_id));
                let p2 = crate::paths::base_dir().join("bots").join(&bot.bot_id);
                if same_dir(&session_cwd, &p1) || same_dir(&session_cwd, &p2) {
                    let target = cur.to_path_buf();
                    let try_bot_rm = |t: &std::path::Path| -> bool {
                        if !t.exists() {
                            return true;
                        }
                        let has_tasks = std::fs::read_dir(t.join("tasks")).ok().is_some_and(|mut d| d.next().is_some());
                        !has_tasks && std::fs::remove_dir_all(t).is_ok()
                    };
                    if !try_bot_rm(&target) {
                        std::thread::spawn(move || {
                            for ms in [200u64, 500, 1000, 2000] {
                                std::thread::sleep(std::time::Duration::from_millis(ms));
                                if try_bot_rm(&target) {
                                    break;
                                }
                            }
                        });
                    }
                }
            }
        }
        self.publish(
            None,
            methods::EV_SESSION_REMOVED,
            json!({ "sessionId": id }),
        );
        if let Some(meta) = browser_meta {
            if delete_profile || !meta.persist {
                let still_referenced = self.is_profile_referenced_excluding(&meta.profile_id, Some(id));
                if !still_referenced {
                    let _ = self.store.delete_browser_profile(&meta.profile_id);
                    self.browsers.evict_and_remove_profile_dir(&meta.profile_id);
                }
            }
        } else {
            let sid_dl = id.to_string();
            std::thread::spawn(move || crate::browser::remove_downloads_dir(&sid_dl));
        }
        Ok(())
    }

    /// Retire any idle child process and wait briefly for it to close so directory handles are released (e.g. on Windows)
    fn retire_idle_process(&self, id: &str, rt: &Arc<SessionRt>, mode: SessionMode) -> bool {
        let tx = rt.proc.lock().unwrap().retire_cmd();
        let had_proc = tx.is_some();
        if let Some(tx) = tx {
            let _ = tx.send(AdapterCmd::Kill);
            for _ in 0..10 {
                if tx.is_closed() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        if mode == SessionMode::Terminal {
            crate::tmux::kill(&crate::tmux::session_name(id));
        }
        had_proc
    }

    /// Record the tool's own session id (used to resume when terminal mode restarts)
    pub fn set_external_id(&self, id: &str, ext: &str) {
        let Ok(rt) = self.get(id) else { return };
        self.persist_info_best_effort(&rt, |i| {
            i.external_id = Some(ext.to_string());
            true
        });
    }

    /// Map `(agent_key, external_id) -> session_id` for all active non-deleted top-level sessions.
    pub fn imported_external_ids(&self) -> HashMap<(String, String), String> {
        let mut out = HashMap::new();
        let sessions = self.sessions.lock().unwrap();
        for rt in sessions.values() {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let info = rt.info.lock().unwrap();
            if info.parent_id.is_some() || info.side_chat {
                continue;
            }
            if let Some(ext) = info.external_id.as_deref().filter(|s| !s.is_empty()) {
                out.insert((info.session_kind_str(), ext.to_string()), info.id.clone());
            }
        }
        out
    }

    /// Serialize concurrent imports / `create(resumeId)` for the same `(agent_key, external_id)`.
    pub(crate) async fn lock_external_import(
        &self,
        agent_key: &str,
        ext_id: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let key = (agent_key.trim().to_string(), ext_id.trim().to_string());
        let mutex = {
            let mut locks = self.import_locks.lock().unwrap();
            if locks.len() > 64 {
                locks.retain(|_, v| Arc::strong_count(v) > 1);
            }
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        mutex.lock_owned().await
    }

    /// Import one or more external tool sessions silently (`launch: false`, zero process spawns)
    /// or import and immediately start (`launch: true`). Deduplicates idempotently by `(tool, external_id)`.
    pub async fn import_history(
        self: &Arc<Self>,
        items: Vec<HistoryImportItem>,
        launch: bool,
    ) -> HistoryImportResponse {
        let mut results = Vec::with_capacity(items.len());
        let mut imported = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;

        for item in items {
            let item_agent = item.agent_id();
            let tool = item.tool;
            let ext_id = item.id.trim().to_string();
            match self.import_one_history(item, launch).await {
                Ok((session_id, already_existed)) => {
                    if already_existed {
                        skipped += 1;
                    } else {
                        imported += 1;
                    }
                    results.push(HistoryImportResultItem {
                        agent: item_agent,
                        tool,
                        external_id: ext_id,
                        session_id,
                        already_existed,
                        error: None,
                        error_detail: None,
                    });
                }
                Err(e) => {
                    failed += 1;
                    results.push(HistoryImportResultItem {
                        agent: item_agent,
                        tool,
                        external_id: ext_id,
                        session_id: String::new(),
                        already_existed: false,
                        error: Some(format!("{e:#}")),
                        error_detail: error_detail_of(&e),
                    });
                }
            }
        }

        HistoryImportResponse {
            results,
            imported,
            skipped,
            failed,
        }
    }

    async fn import_one_history(
        self: &Arc<Self>,
        item: HistoryImportItem,
        launch: bool,
    ) -> Result<(String, bool)> {
        let tool = item.tool;
        let settings = self.settings.read().unwrap().clone();
        let agent = item
            .agent
            .as_ref()
            .and_then(|aid| self.agents.resolve(aid, &settings))
            .or_else(|| self.agents.resolve_legacy(tool, None, &settings))
            .filter(|a| a.history().is_some_and(|h| h.supports_import()))
            .ok_or_else(|| {
                AppError::unsupported(
                    "history.toolUnsupported",
                    "This tool does not support importing history",
                )
            })?;
        let ext_id = item.id.trim().to_string();
        if ext_id.is_empty() {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "history.missingExternalId", "Missing external session ID").into());
        }

        let import_agent_key = agent.id().as_str().to_string();
        let _import_guard = self.lock_external_import(&import_agent_key, &ext_id).await;

        // Idempotent deduplication by `(agent_key, external_id)` across active top-level sessions
        if let Some(existing_id) = self.imported_external_ids().get(&(import_agent_key, ext_id.clone())).cloned() {
            if launch {
                if let Ok(rt) = self.get(&existing_id) {
                    let should_resume = {
                        let info = rt.info.lock().unwrap();
                        info.status == SessionStatus::Exited || info.status == SessionStatus::Error
                    };
                    if should_resume && self.running_tx(&rt).is_none() {
                        self.resume(&existing_id, 120, 32)?;
                    }
                }
            }
            return Ok((existing_id, true));
        }

        let mode = item.mode.unwrap_or(SessionMode::Structured);
        let raw_cwd = if item.cwd.trim().is_empty() {
            crate::paths::home()
        } else {
            crate::paths::expand(item.cwd.trim())
        };
        let cwd_str = raw_cwd.display().to_string();

        let (account_id, account_label, target_dir) = match item.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(aid) => match self.accounts.resolve_exact(agent.id(), aid) {
                Some(acc) => (Some(acc.id), Some(acc.label), acc.data_dir),
                None => {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "account.selectedNotFound",
                        format!("Selected account not found: {aid}"),
                    )
                    .param("id", aid)
                    .into());
                }
            },
            None => match self.accounts.resolve(agent.id(), None) {
                Some(acc) => (Some(acc.id), Some(acc.label), acc.data_dir),
                None => (None, None, None),
            },
        };

        if let (Some(ref aid), Some(hist)) = (&account_id, agent.history()) {
            if hist.supports_account_history_copy()
                && target_dir.is_some()
                && !hist.session_exists(&ext_id, target_dir.as_deref())
            {
                let src_path = hist.session_file(&ext_id, None);
                self.accounts
                    .copy_session_history_from_path(agent.id(), src_path.as_deref(), aid, &ext_id)
                    .map_err(|e| {
                        AppError::i18n(
                            "account.copySessionFailed",
                            format!("Failed to copy {} session to selected account: {e:#}", agent.id().as_str()),
                        )
                        .param("tool", agent.id().as_str())
                        .param("agent", agent.id().as_str())
                        .param_cause("cause", error_detail_of(&e), format!("{e:#}"))
                    })?;
            }
        }

        let session_worktree = if mode == SessionMode::Structured && raw_cwd.is_dir() {
            crate::gitops::detect_existing_worktree(&cwd_str)
        } else {
            None
        };

        let offline_evs = if mode == SessionMode::Structured
            && agent.history().is_some_and(|h| h.offline_readable())
        {
            let ext_clone = ext_id.clone();
            let td_clone = target_dir.clone();
            let agent_clone = agent.clone();
            tokio::task::spawn_blocking(move || {
                agent_clone
                    .history()
                    .map(|h| h.read_offline(&ext_clone, td_clone.as_deref()))
                    .unwrap_or_else(|| Ok(vec![]))
            })
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default()
        } else {
            vec![]
        };

        let orig_ts = item.updated_at.filter(|&t| t > 0).unwrap_or_else(now_ms);
        let id = uuid::Uuid::new_v4().to_string();
        let last_seq = offline_evs.len() as i64;
        let info = SessionInfo {
            id: id.clone(),
            agent: item.agent.or_else(|| AgentId::from_tool_kind(tool, None)),
            tool,
            mode,
            cwd: cwd_str,
            title: item.title.unwrap_or_default(),
            title_auto: false,
            status: if launch { SessionStatus::Starting } else { SessionStatus::Exited },
            external_id: Some(ext_id),
            created_at: orig_ts,
            updated_at: if launch { now_ms() } else { orig_ts },
            last_process_error_at: None,
            last_seq,
            pending_permissions: 0,
            usage: Usage::default(),
            model_config_pending: false,
            model_config_options: vec![],
            model: None,
            command: None,
            context_percent: None,
            permission_mode: Some("default".into()),
            effort: None,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: None,
            workspace_dir: None,
            side_chat: false,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: false,
            browser_use: false,
            browser_profile_id: None,
            pending: None,
            turn: None,
            bot: None,
            client_mcp: vec![],
            append_system_prompt: None,
            account_id,
            account_label,
            checkpoints: vec![],
            review: None,
            collab: None,
            worktree: session_worktree,
            browser: None,
            acp_agent_id: None,
            acp_agent_name: None,
            ai_dispatched: false,
            user_taken_over: false,
            active_schedule_count: 0,
        };

        self.store.save_session_with_events(&info, &offline_evs, orig_ts)?;

        let rt = Arc::new(new_rt(info.clone()));
        self.sessions.lock().unwrap().insert(info.id.clone(), rt.clone());

        if !launch {
            self.broadcast_updated(&info);
            return Ok((info.id, false));
        }

        let replay = self.needs_history_replay(&info);
        let started = self
            .spec_for(&info, replay, 120, 32)
            .and_then(|spec| self.launch(&rt, spec));
        if let Err(e) = started {
            rt.deleted.store(true, Ordering::Release);
            self.memories.remove_session(&info.id);
            self.session_mcp.remove_session(&info.id);
            self.review_mcp.remove_session(&info.id);
            self.console_mcp.remove_session(&info.id);
            self.bot_mcp.remove_session(&info.id);
            self.sessions.lock().unwrap().remove(&info.id);
            {
                let _persist = rt.persist_lock.lock().unwrap();
                let _ = self.store.delete_session(&info.id);
            }
            return Err(e);
        }
        {
            let _persist = rt.persist_lock.lock().unwrap();
            if !rt.deleted.load(Ordering::Acquire) {
                self.broadcast_updated(&rt.info.lock().unwrap());
            }
        }
        Ok((info.id, false))
    }

    pub fn rename(self: &Arc<Self>, id: &str, title: &str) -> Result<()> {
        let rt = self.get(id)?;
        let non_empty = !title.trim().is_empty();
        let Some(info) = self.persist_info(&rt, |i| {
            i.title = title.to_string();
            i.title_auto = false;
            if non_empty {
                rt.title_auto.store(false, Ordering::Release);
                rt.title_naming_hint_sent.store(true, Ordering::Release);
            }
            true
        })? else {
            return Ok(());
        };
        if info.worktree.as_ref().is_some_and(|w| w.temporary_branch) && non_empty {
            self.maybe_auto_rename_worktree(id, title);
        }
        Ok(())
    }

    pub fn backlog(&self, id: &str, since: i64) -> Result<Vec<Event>> {
        self.get(id)?;
        self.store.events_since(id, since, 20_000)
    }

    pub fn append_backlog_json(&self, id: &str, since: i64, out: &mut String) -> Result<i64> {
        self.get(id)?;
        self.store.append_events_since_json(id, since, 20_000, out)
    }

    /// The latest limit events (before empty) or the limit events before `before`, so long sessions don't have to be sent all at once on open.
    /// `limit == 0` returns an empty list plus whether any matching events exist (`hasMore`).
    pub fn backlog_tail(&self, id: &str, before: Option<i64>, limit: usize) -> Result<(Vec<Event>, bool)> {
        self.get(id)?;
        self.store.events_tail(id, before, limit.min(20_000))
    }

    pub fn append_backlog_tail_json(
        &self,
        id: &str,
        before: Option<i64>,
        limit: usize,
        out: &mut String,
    ) -> Result<(bool, i64)> {
        self.get(id)?;
        self.store.append_events_tail_json(id, before, limit.min(20_000), out)
    }

    pub fn user_messages(&self, id: &str) -> Result<Vec<UserMessageSummary>> {
        self.get(id)?;
        self.store.user_messages(id)
    }

    pub fn term_snapshot(&self, id: &str) -> Result<Vec<u8>> {
        let rt = self.get(id)?;
        let t = rt.term.lock().unwrap();
        let (a, b) = t.as_slices();
        Ok([a, b].concat())
    }

    /// Snapshot of currently in-progress (unfinalized) assistant text and thinking streams for `session.subscribe`.
    pub fn live_snapshot(&self, id: &str) -> Result<LiveStreamSnapshot> {
        let rt = self.get(id)?;
        let turn_rt = rt.turn.lock().unwrap();
        Ok(LiveStreamSnapshot {
            text: turn_rt.live_text.snapshot(),
            thinking: turn_rt.live_thinking.snapshot(),
        })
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

    /// Remember the client's UI language for the continue message
    pub fn set_ui_lang(&self, lang: &str) -> Result<()> {
        self.set_ui_lang_with(lang, crate::settings::save)
    }

    fn set_ui_lang_with(&self, lang: &str, save: impl FnOnce(&DaemonSettings) -> Result<()>) -> Result<()> {
        if !matches!(lang, "zh" | "en") {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "settings.unknownLang",
                format!("Unknown language: {lang}"),
            )
            .param("lang", lang)
            .into());
        }
        let _guard = self.settings_write.lock().unwrap();
        let mut next = self.settings.read().unwrap().clone();
        if next.ui_lang.as_deref() != Some(lang) {
            next.ui_lang = Some(lang.to_string());
            save(&next)?;
            *self.settings.write().unwrap() = next;
        }
        Ok(())
    }

    /// Validate, persist, and commit a settings update atomically with respect to concurrent settings/language writes.
    pub fn update_settings(&self, p: Value) -> Result<(DaemonSettings, DaemonSettings)> {
        self.update_settings_with(p, crate::settings::save)
    }

    fn update_settings_with(
        &self,
        p: Value,
        save: impl FnOnce(&DaemonSettings) -> Result<()>,
    ) -> Result<(DaemonSettings, DaemonSettings)> {
        let _guard = self.settings_write.lock().unwrap();
        let old = self.settings.read().unwrap().clone();
        let mut new: DaemonSettings = serde_json::from_value(p.clone())?;
        let has_agents = p.get("agents").is_some();
        let has_tools = p.get("tools").is_some();
        match (has_agents, has_tools) {
            (false, false) => {
                new.agents = old.agents.clone();
                new.tools = old.tools.clone();
            }
            (true, false) => {
                new.tools = new.agents.clone();
            }
            (false, true) => {
                new.agents = new.tools.clone();
            }
            (true, true) => {
                if new.agents != old.agents {
                    new.tools = new.agents.clone();
                } else if new.tools != old.tools {
                    new.agents = new.tools.clone();
                } else {
                    new.sync_agent_tool_mirrors();
                }
            }
        }
        if p.get("mcpServers").is_none() {
            new.mcp_servers = old.mcp_servers.clone();
        } else if let Some(raw_servers) = p.get("mcpServers").and_then(Value::as_array) {
            for (srv, raw) in new.mcp_servers.iter_mut().zip(raw_servers.iter()) {
                let old_srv = old.mcp_servers.iter().find(|s| s.name == srv.name);
                srv.reconcile_selection(
                    old_srv,
                    raw.get("agents").is_some(),
                    raw.get("tools").is_some(),
                );
            }
        }
        if p.get("acpAgents").is_none() {
            new.acp_agents = old.acp_agents.clone();
        }
        if p.get("memory").is_none() {
            new.memory = old.memory.clone();
        }
        if p.get("consoleMcp").is_none() {
            new.console_mcp = old.console_mcp.clone();
        } else if p["consoleMcp"].get("external").is_none() {
            new.console_mcp.external = old.console_mcp.external.clone();
        }
        // Normalize and validate registered external MCP principals
        let mut seen_ext_ids = std::collections::HashSet::new();
        for principal in &mut new.console_mcp.external.principals {
            principal.id = principal.id.trim().to_ascii_lowercase();
            if !crate::capabilities::policy::is_valid_principal_slug(&principal.id) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "console.invalidExternalPrincipalId",
                    format!(
                        "Invalid external MCP principal ID `{}` (expected lowercase letters, digits, '_' or '-', 1..=64 chars)",
                        principal.id
                    ),
                )
                .param("id", principal.id.clone())
                .into());
            }
            if !seen_ext_ids.insert(principal.id.clone()) {
                return Err(AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "console.duplicateExternalPrincipalId",
                    format!("Duplicate external MCP principal ID: {}", principal.id),
                )
                .param("id", principal.id.clone())
                .into());
            }
            principal.allowed_roots.retain(|r| !r.trim().is_empty());
        }
        new.console_mcp.external.allowed_roots.retain(|r| !r.trim().is_empty());
        if p.get("uiLang").is_none() {
            new.ui_lang = old.ui_lang.clone();
        }
        if p.get("autoResumeMaxHits").is_none() {
            new.auto_resume_max_hits = old.auto_resume_max_hits;
        }
        new.memory.write_policy = new.memory.normalized_policy().into();
        crate::mcp::keep_secrets(&mut new, &old)?;
        crate::mcp::validate(&new)?;
        crate::acp_agents::keep_secrets(&mut new, &old)?;
        crate::acp_agents::validate(&new)?;
        save(&new)?;
        *self.settings.write().unwrap() = new.clone();
        Ok((old, new))
    }

    /// The turn cut off by a restart is being dealt with (a message goes out, or the user dismissed it)
    fn clear_interrupted(&self, rt: &SessionRt) {
        self.persist_info_best_effort(rt, |i| {
            if !i.restart_interrupted {
                return false;
            }
            i.restart_interrupted = false;
            true
        });
    }

    /// `session.interrupted`: continue sends the "finish what was cut off" message (queued messages follow after that
    /// turn, unless the queue is held); dismiss only drops the flag
    pub fn interrupted_action(self: &Arc<Self>, id: &str, action: &str) -> Result<()> {
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        if !info.restart_interrupted {
            return Err(AppError::i18n(
                "session.noRestartInterruptedTurn",
                "This session has no turn interrupted by a restart",
            )
            .into());
        }
        match action {
            "continue" => self.send(id, &self.restart_continue_text(&info), vec![], false, None),
            "dismiss" => {
                self.clear_interrupted(&rt);
                Ok(())
            }
            _ => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.unknownAction",
                format!("Unknown action: {action}"),
            )
            .param("action", action)
            .into()),
        }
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

    fn is_browser_copilot(&self, info: &SessionInfo) -> bool {
        if !info.side_chat || info.mode != SessionMode::Structured || !self.session_supports_mcp(info) {
            return false;
        }
        let Some(pid) = info.parent_id.as_deref() else {
            return false;
        };
        self.info(pid)
            .ok()
            .is_some_and(|p| p.tool == ToolKind::Browser && p.browser.as_ref().is_some_and(|b| b.engine == BrowserEngine::Cdp))
    }

    fn ensure_copilot_browser(&self, info: &SessionInfo) -> bool {
        if !info.side_chat || info.mode != SessionMode::Structured || !self.session_supports_mcp(info) {
            return false;
        }
        let Some(pid) = info.parent_id.as_deref() else {
            return false;
        };
        let Ok(parent) = self.info(pid) else {
            return false;
        };
        if parent.tool != ToolKind::Browser {
            return false;
        }
        let Some(meta) = parent.browser.as_ref().filter(|b| b.engine == BrowserEngine::Cdp) else {
            return false;
        };
        let settings = self.settings.read().unwrap().clone();
        let ok = self.browsers.configure_container(&parent.id, &meta.profile_id, &settings).is_ok()
            && self.browsers.configure_shared(&info.id, &parent.id, &settings).is_ok();
        if ok {
            let target_pid = Some(meta.profile_id.clone());
            if let Ok(crt) = self.get(&info.id) {
                self.persist_info_best_effort(&crt, |ci| {
                    if ci.browser_use && ci.browser_profile_id == target_pid {
                        return false;
                    }
                    ci.browser_use = true;
                    ci.browser_profile_id = target_pid.clone();
                    true
                });
            }
        }
        ok
    }

    /// Collect session IDs of all live `ToolKind::Browser` parent sessions so shared Ask AI Copilot
    /// `side_chat` children are not double-counted or treated as independent profile consumers.
    fn live_browser_session_ids(&self, rts: &[Arc<SessionRt>]) -> HashSet<String> {
        let mut ids = HashSet::new();
        for rt in rts {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = rt.info.lock().unwrap();
            if i.tool == ToolKind::Browser || i.browser.is_some() {
                ids.insert(i.id.clone());
            }
        }
        ids
    }

    /// Whether any session (Browser session or AI session via `browser_profile_id`) or active browser grant
    /// (such as a File Panel `fpweb-*` CDP tab) other than `excluding_sid` (and its child sessions) references `profile_id`.
    pub fn is_profile_referenced_excluding(&self, profile_id: &str, excluding_sid: Option<&str>) -> bool {
        let rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let browser_parents = self.live_browser_session_ids(&rts);
        for other in rts {
            if other.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = other.info.lock().unwrap();
            if excluding_sid.is_some_and(|ex| i.id == ex || i.parent_id.as_deref() == Some(ex)) {
                continue;
            }
            if i.side_chat && i.parent_id.as_ref().is_some_and(|p| browser_parents.contains(p)) {
                continue;
            }
            if i.browser.as_ref().is_some_and(|b| b.profile_id == profile_id)
                || i.browser_profile_id.as_deref() == Some(profile_id)
            {
                return true;
            }
        }
        self.browsers.has_grants_for_profile_excluding(profile_id, excluding_sid)
    }

    /// Async pre-delete cleanup for `SESSION_DELETE`: closes the session's browser scope and, when deleting an
    /// unreferenced container (`delete_profile || !meta.persist`), shuts down its `ProfileHost` Chrome before disk removal.
    pub async fn prepare_session_delete(&self, sid: &str, delete_profile: bool) {
        let browser_meta = self
            .get(sid)
            .ok()
            .and_then(|rt| rt.info.lock().unwrap().browser.clone());
        if let Some(meta) = browser_meta {
            self.browsers.close_container_slot(sid).await;
            if (delete_profile || !meta.persist)
                && !self.is_profile_referenced_excluding(&meta.profile_id, Some(sid))
            {
                self.browsers.close_profile_slots(&meta.profile_id).await;
            }
        }
    }

    fn count_profile_consumers(&self) -> HashMap<String, u32> {
        let rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let browser_parents = self.live_browser_session_ids(&rts);
        let mut counts: HashMap<String, u32> = HashMap::new();
        let mut counted_sids: HashSet<String> = HashSet::new();
        for rt in rts {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = rt.info.lock().unwrap();
            if let Some(b) = &i.browser {
                *counts.entry(b.profile_id.clone()).or_default() += 1;
                counted_sids.insert(i.id.clone());
            } else if i.side_chat && i.parent_id.as_ref().is_some_and(|p| browser_parents.contains(p)) {
                // Shared Ask AI Copilot side chat follows its parent Browser session (matches `active_profile_counts` skipping `g.shared`).
                counted_sids.insert(i.id.clone());
            } else if let Some(pid) = &i.browser_profile_id {
                *counts.entry(pid.clone()).or_default() += 1;
                counted_sids.insert(i.id.clone());
            }
        }
        for (pid, n) in self.browsers.active_profile_counts(&counted_sids) {
            *counts.entry(pid).or_default() += n;
        }
        counts
    }

    pub fn list_browser_profiles(&self) -> Result<Vec<BrowserProfileView>> {
        let profiles = self.store.list_browser_profiles()?;
        let counts = self.count_profile_consumers();
        Ok(profiles
            .into_iter()
            .map(|profile| {
                let session_count = counts.get(&profile.id).copied().unwrap_or(0);
                let cdp_size_bytes = crate::browser::dir_size_bytes(&crate::browser::container_dir(&profile.id));
                BrowserProfileView {
                    profile,
                    session_count,
                    cdp_size_bytes,
                }
            })
            .collect())
    }

    pub fn create_browser_profile(&self, p: &Value) -> Result<BrowserProfileView> {
        let now = now_ms();
        let id = format!("bp-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let name = p["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let count = self.store.list_browser_profiles().map(|v| v.len() + 1).unwrap_or(1);
                format!("Container {count}")
            });
        let color = normalize_browser_color(p["color"].as_str());
        let is_default = p["isDefault"].as_bool().unwrap_or(false);
        if let Some(src) = p["cloneFrom"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if !crate::browser::is_safe_profile_id(src) || self.store.get_browser_profile(src)?.is_none() {
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "browser.cloneSourceNotFound",
                    format!("Source container to clone not found: {src}"),
                )
                .param("id", src)
                .into());
            }
            crate::browser::clone_container_dir(src, &id)?;
        }
        let profile = BrowserProfile { id: id.clone(), name, color, is_default, created_at: now, updated_at: now };
        self.store.save_browser_profile(&profile)?;
        let cdp_size_bytes = crate::browser::dir_size_bytes(&crate::browser::container_dir(&id));
        Ok(BrowserProfileView { profile, session_count: 0, cdp_size_bytes })
    }

    pub fn update_browser_profile(&self, id: &str, p: &Value) -> Result<BrowserProfileView> {
        if !crate::browser::is_safe_profile_id(id) {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
        }
        let mut profile = self
            .store
            .get_browser_profile(id)?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "browser.profileNotFound",
                    format!("Browser container not found: {id}"),
                )
                .param("id", id)
            })?;
        let old_name = profile.name.clone();
        if let Some(name) = p["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            profile.name = name.to_string();
        }
        if let Some(color) = p["color"].as_str() {
            profile.color = normalize_browser_color(Some(color));
        }
        if let Some(def) = p["isDefault"].as_bool() {
            profile.is_default = def;
        }
        profile.updated_at = now_ms();
        self.store.save_browser_profile(&profile)?;

        let rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in rts {
            let matches = rt
                .info
                .lock()
                .unwrap()
                .browser
                .as_ref()
                .is_some_and(|b| b.profile_id == id);
            if matches {
                self.persist_info_best_effort(&rt, |info| {
                    if let Some(b) = &mut info.browser {
                        b.profile_name = profile.name.clone();
                        b.color = profile.color.clone();
                        if info.title == old_name {
                            info.title = profile.name.clone();
                        }
                        true
                    } else {
                        false
                    }
                });
            }
        }
        let count = self.count_profile_consumers().get(id).copied().unwrap_or(0);
        let cdp_size_bytes = crate::browser::dir_size_bytes(&crate::browser::container_dir(id));
        Ok(BrowserProfileView { profile, session_count: count, cdp_size_bytes })
    }

    pub async fn delete_browser_profile(self: &Arc<Self>, id: &str, force: bool) -> Result<()> {
        if !crate::browser::is_safe_profile_id(id) {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
        }
        let total_in_use = self.count_profile_consumers().get(id).copied().unwrap_or(0) as usize;
        let all_rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let browser_parents = self.live_browser_session_ids(&all_rts);
        let mut refs: Vec<String> = Vec::new();
        let mut ai_bound: Vec<Arc<SessionRt>> = Vec::new();
        for rt in all_rts {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = rt.info.lock().unwrap();
            if i.browser.as_ref().is_some_and(|b| b.profile_id == id) {
                refs.push(i.id.clone());
            } else if !(i.side_chat && i.parent_id.as_ref().is_some_and(|p| browser_parents.contains(p)))
                && i.browser_profile_id.as_deref() == Some(id)
            {
                drop(i);
                ai_bound.push(rt);
            }
        }
        let active_refs = total_in_use.max(refs.len() + ai_bound.len());
        if active_refs > 0 && !force {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "browser.profileInUse",
                format!(
                    "{active_refs} browser session(s) are using this container; delete or switch them first"
                ),
            )
            .param("count", active_refs)
            .into());
        }
        let settings = self.settings.read().unwrap().clone();
        for rt in ai_bound {
            let sid = rt.info.lock().unwrap().id.clone();
            let _ = self.browsers.switch_profile(&sid, None, None, &settings).await;
            self.persist_info_best_effort(&rt, |info| {
                info.browser_profile_id = None;
                true
            });
        }
        self.browsers.close_profile_slots(id).await;
        for sid in refs {
            let _ = self.delete_with_opts(&sid, false);
        }
        self.store.delete_browser_profile(id)?;
        let pid = id.to_string();
        tokio::task::spawn_blocking(move || crate::browser::remove_container_dir(&pid)).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn update_browser_session(self: &Arc<Self>, sid: &str, p: &Value) -> Result<SessionInfo> {
        self.update_browser_session_for_peer(sid, p, true).await
    }

    pub async fn update_browser_session_for_peer(
        self: &Arc<Self>,
        sid: &str,
        p: &Value,
        local: bool,
    ) -> Result<SessionInfo> {
        let rt = self.get(sid)?;
        let current = rt.info.lock().unwrap().clone();
        if current.tool != ToolKind::Browser {
            return Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into());
        }
        let cur_meta = current
            .browser
            .clone()
            .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
        let requested_engine = match p.get("engine") {
            Some(v) => Some(
                serde_json::from_value::<BrowserEngine>(v.clone())
                    .map_err(|_| AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidEngine", "Invalid browser engine"))?,
            ),
            None => None,
        };
        if !local && requested_engine == Some(BrowserEngine::Native) {
            return Err(AppError::unsupported(
                "browser.remoteNativeUnsupported",
                "Remote hosts only support Host Chrome (CDP) browser mode",
            )
            .into());
        }
        let target_engine = requested_engine.unwrap_or(cur_meta.engine);
        let target_profile_id = p["profileId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cur_meta.profile_id)
            .to_string();
        if !crate::browser::is_safe_profile_id(&target_profile_id) {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
        }
        let prof = if target_profile_id != cur_meta.profile_id {
            Some(
                self.store
                    .get_browser_profile(&target_profile_id)?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "browser.profileNotFound",
                            format!("Browser container not found: {target_profile_id}"),
                        )
                        .param("id", target_profile_id.clone())
                    })?,
            )
        } else {
            None
        };
        let settings = self.settings.read().unwrap().clone();
        let switching_cdp_profile =
            cur_meta.engine == BrowserEngine::Cdp && target_engine == BrowserEngine::Cdp && target_profile_id != cur_meta.profile_id;
        if switching_cdp_profile {
            self.browsers.close_container_slot(sid).await;
        }
        if target_engine == BrowserEngine::Cdp {
            self.browsers.configure_container(sid, &target_profile_id, &settings)?;
        }

        let new_tabs: Option<Vec<BrowserTabState>> = p
            .get("tabs")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let new_active_tab: Option<Option<String>> = p
            .get("activeTab")
            .map(|v| v.as_str().map(str::to_string));
        let new_persist = p["persist"].as_bool();
        let new_title = p["title"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);

        let updated = self.persist_info(&rt, |info| {
            let Some(b) = &mut info.browser else { return false };
            b.engine = target_engine;
            if let Some(ref prof) = prof {
                b.profile_id = prof.id.clone();
                b.profile_name = prof.name.clone();
                b.color = prof.color.clone();
            }
            if let Some(ref tabs) = new_tabs {
                b.tabs = tabs.clone();
            }
            if let Some(ref at) = new_active_tab {
                b.active_tab = at.clone();
            }
            if let Some(per) = new_persist {
                b.persist = per;
            }
            if let Some(ref t) = new_title {
                info.title = t.clone();
            }
            info.updated_at = now_ms();
            true
        })?;
        if target_engine == BrowserEngine::Native {
            // Persist `Native` before closing the CDP slot so concurrent CDP RPCs are rejected immediately
            // and cannot re-register a stray resident BrowserSession slot during the async close window.
            if cur_meta.engine == BrowserEngine::Cdp || self.browsers.enabled(sid) {
                self.browsers.close_container_slot(sid).await;
            }
        } else if switching_cdp_profile {
            // Re-ensure target profile slot in case a concurrent RPC re-configured the old profile during await
            self.browsers.configure_container(sid, &target_profile_id, &settings)?;
        }
        let needs_copilot_sync =
            target_engine != cur_meta.engine || target_profile_id != cur_meta.profile_id;
        if needs_copilot_sync {
            // Sync child Ask AI side chats only when engine or container identity changed,
            // so saving tabs leaves live tickets and pause state intact.
            let child_ids: Vec<String> = self
                .sessions
                .lock()
                .unwrap()
                .values()
                .filter_map(|child| {
                    let ci = child.info.lock().unwrap();
                    (ci.parent_id.as_deref() == Some(sid) && ci.side_chat).then(|| ci.id.clone())
                })
                .collect();
            for cid in child_ids {
                if let Ok(crt) = self.get(&cid) {
                    let enabled = if target_engine == BrowserEngine::Cdp {
                        self.browsers.configure_shared(&cid, sid, &settings).is_ok()
                    } else {
                        false
                    };
                    let ci_mode = crt.info.lock().unwrap().mode;
                    self.retire_idle_process(&cid, &crt, ci_mode);
                    let next_pid = enabled.then(|| target_profile_id.clone());
                    self.persist_info_best_effort(&crt, |ci| {
                        if ci.browser_use == enabled && ci.browser_profile_id == next_pid {
                            return false;
                        }
                        ci.browser_use = enabled;
                        ci.browser_profile_id = next_pid.clone();
                        true
                    });
                }
            }
        }
        updated.ok_or_else(|| AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into())
    }

    pub async fn browser_session_tabs(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        let info = self.info(sid)?;
        if info.tool != ToolKind::Browser {
            return Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into());
        }
        let meta = info
            .browser
            .as_ref()
            .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
        if meta.engine != BrowserEngine::Cdp {
            return Err(AppError::unsupported(
                "browser.requiresCdpMode",
                "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
            )
            .into());
        }
        let settings = self.settings.read().unwrap().clone();
        self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
        let action = p["action"].as_str().unwrap_or("start");
        match action {
            "start" => {
                self.browsers.start(sid, &settings).await?;
                if p.get("tabs").is_some() {
                    self.browsers.navigate(sid, "syncTabs", p, &settings).await?;
                }
            }
            _ => self.browsers.navigate(sid, action, p, &settings).await?,
        }
        Ok(self.browser_status(Some(sid)))
    }

    pub async fn browser_session_cookies(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        let settings = self.settings.read().unwrap().clone();
        if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return self.browsers.profile_cookies(pid, p, &settings).await;
        }
        if crate::browser::is_panel_view_id(sid) {
            return self.browsers.session_cookies(sid, p, &settings).await;
        }
        let info = self.info(sid)?;
        if info.tool == ToolKind::Browser {
            let meta = info
                .browser
                .as_ref()
                .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
            if meta.engine != BrowserEngine::Cdp {
                return Err(AppError::unsupported(
                    "browser.requiresCdpMode",
                    "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
                )
                .into());
            }
            self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
            return self.browsers.session_cookies(sid, p, &settings).await;
        }
        if self.browsers.enabled(sid) {
            return self.browsers.session_cookies(sid, p, &settings).await;
        }
        Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into())
    }

    pub async fn browser_session_clear_data(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        let cookies = p["cookies"].as_bool().unwrap_or(false);
        let cache = p["cache"].as_bool().unwrap_or(false);
        if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            self.browsers.session_clear_data(sid, pid, cookies, cache).await?;
            return Ok(json!({ "ok": true }));
        }
        if crate::browser::is_panel_view_id(sid) {
            let pid = self.browsers.session_profile_id(sid).ok_or_else(|| {
                AppError::i18n("browser.missingProfileConfig", "Browser view is missing container configuration")
            })?;
            self.browsers.session_clear_data(sid, &pid, cookies, cache).await?;
            return Ok(json!({ "ok": true }));
        }
        let info = self.info(sid)?;
        if info.tool != ToolKind::Browser {
            return Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into());
        }
        let meta = info
            .browser
            .as_ref()
            .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
        self.browsers
            .session_clear_data(sid, &meta.profile_id, cookies, cache)
            .await?;
        Ok(json!({ "ok": true }))
    }

    pub async fn browser_session_downloads(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return self.browsers.session_downloads(sid, Some(pid), p).await;
        }
        if crate::browser::is_panel_view_id(sid) {
            let pid = self.browsers.session_profile_id(sid);
            return self.browsers.session_downloads(sid, pid.as_deref(), p).await;
        }
        let info = self.info(sid)?;
        if info.tool == ToolKind::Browser {
            let pid = info.browser.as_ref().map(|b| b.profile_id.clone());
            return self.browsers.session_downloads(sid, pid.as_deref(), p).await;
        }
        let pid = self.browsers.session_profile_id(sid);
        self.browsers.session_downloads(sid, pid.as_deref(), p).await
    }

    pub async fn browser_session_devtools(self: &Arc<Self>, sid: &str) -> Result<Value> {
        let settings = self.settings.read().unwrap().clone();
        if crate::browser::is_panel_view_id(sid) {
            return self.browsers.session_devtools(sid, &settings).await;
        }
        let info = self.info(sid)?;
        if info.tool == ToolKind::Browser {
            let meta = info
                .browser
                .as_ref()
                .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
            if meta.engine != BrowserEngine::Cdp {
                return Err(AppError::unsupported(
                    "browser.requiresCdpMode",
                    "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
                )
                .into());
            }
            self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
            return self.browsers.session_devtools(sid, &settings).await;
        }
        if self.browsers.enabled(sid) {
            return self.browsers.session_devtools(sid, &settings).await;
        }
        Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into())
    }

    pub fn list_browser_bookmarks(&self) -> Result<Vec<BrowserBookmark>> {
        self.store.list_browser_bookmarks()
    }

    pub fn create_browser_bookmark(&self, p: &Value) -> Result<BrowserBookmark> {
        let kind = if p["kind"].as_str() == Some("folder") {
            "folder".to_string()
        } else {
            "bookmark".to_string()
        };
        let parent_id = p["parentId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if kind == "folder" && parent_id.is_some() {
            return Err(AppError::unsupported("browser.bookmarkNoNestedFolders", "Bookmark bar does not support nested folders").into());
        }
        if let Some(ref pid) = parent_id {
            let folder = self
                .store
                .get_browser_bookmark(pid)?
                .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "browser.bookmarkFolderNotFound", "Target bookmark folder not found"))?;
            if folder.kind != "folder" {
                return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.bookmarkParentNotFolder", "Target parent is not a bookmark folder").into());
            }
        }
        let url = if kind == "bookmark" {
            let u = p["url"].as_str().map(str::trim).unwrap_or("");
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "browser.bookmarkInvalidUrl",
                    "Bookmark URL must start with http:// or https://",
                )
                .into());
            }
            u.to_string()
        } else {
            String::new()
        };
        let title = p["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| if kind == "bookmark" { Some(url.clone()) } else { None })
            .ok_or_else(|| AppError::coded(error_codes::INVALID_PARAMS, "browser.bookmarkFolderNameEmpty", "Folder name cannot be empty"))?;

        let existing = self.store.list_browser_bookmarks()?;
        let position = p["position"].as_i64().unwrap_or_else(|| {
            existing
                .iter()
                .filter(|b| b.parent_id == parent_id)
                .map(|b| b.position)
                .max()
                .map_or(0, |m| m + 1)
        });
        let now = now_ms();
        let bm = BrowserBookmark {
            id: format!("bm-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            kind,
            title,
            url,
            parent_id,
            position,
            created_at: now,
            updated_at: now,
        };
        self.store.save_browser_bookmark(&bm)?;
        Ok(bm)
    }

    pub fn update_browser_bookmark(&self, id: &str, p: &Value) -> Result<BrowserBookmark> {
        let id = id.trim();
        let mut bm = self
            .store
            .get_browser_bookmark(id)?
            .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "browser.bookmarkNotFound", "Bookmark not found"))?;
        if let Some(t) = p["title"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            bm.title = t.to_string();
        }
        if bm.kind == "bookmark" {
            if let Some(u) = p["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !(u.starts_with("http://") || u.starts_with("https://")) {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.bookmarkInvalidUrl",
                        "Bookmark URL must start with http:// or https://",
                    )
                    .into());
                }
                bm.url = u.to_string();
            }
        }
        if let Some(parent_val) = p.get("parentId") {
            let next_parent = parent_val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if bm.kind == "folder" && next_parent.is_some() {
                return Err(AppError::unsupported("browser.bookmarkNoNestedFolders", "Bookmark bar does not support nested folders").into());
            }
            if let Some(ref pid) = next_parent {
                if *pid == bm.id {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.bookmarkMoveIntoSelf",
                        "Cannot move a bookmark under itself",
                    )
                    .into());
                }
                let folder = self
                    .store
                    .get_browser_bookmark(pid)?
                    .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "browser.bookmarkFolderNotFound", "Target bookmark folder not found"))?;
                if folder.kind != "folder" {
                    return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.bookmarkParentNotFolder", "Target parent is not a bookmark folder").into());
                }
            }
            bm.parent_id = next_parent;
        }
        if let Some(pos) = p["position"].as_i64() {
            bm.position = pos;
        }
        bm.updated_at = now_ms();
        self.store.save_browser_bookmark(&bm)?;
        Ok(bm)
    }

    pub fn delete_browser_bookmark(&self, id: &str) -> Result<()> {
        self.store.delete_browser_bookmark(id.trim())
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

fn count_users(evs: &[EventBody]) -> usize {
    evs.iter().filter(|e| matches!(e, EventBody::UserMessage { .. })).count()
}

/// Skip the first skip user messages (with their replies) and return the events after them
fn after_users(evs: Vec<EventBody>, skip: usize) -> Vec<EventBody> {
    let mut seen = 0;
    evs.into_iter()
        .filter(|e| {
            if matches!(e, EventBody::UserMessage { .. }) {
                seen += 1;
            }
            seen > skip
        })
        .collect()
}

/// Take ctx characters on each side of the match and flatten into one line
fn around(text: &str, q: &str, ctx: usize) -> String {
    let ql = q.to_lowercase();
    if ql.is_empty() {
        around_tokens(text, &[], ctx, ctx)
    } else {
        around_tokens(text, &[ql], ctx, ctx)
    }
}

/// Flatten whitespace and take `before_ctx` characters before and `after_ctx` characters after the
/// earliest matched token (safe for any Unicode case-folding length changes).
fn around_tokens(text: &str, tokens_lower: &[String], before_ctx: usize, after_ctx: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = one.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let lower = one.to_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for tok in tokens_lower {
        if tok.is_empty() {
            continue;
        }
        if let Some(byte_idx) = lower.find(tok.as_str()) {
            let char_pos = lower[..byte_idx].chars().count().min(chars.len());
            let tok_chars = tok.chars().count();
            match best {
                Some((cur, _)) if char_pos >= cur => {}
                _ => best = Some((char_pos, tok_chars)),
            }
        }
    }
    let (pos, tok_len) = best.unwrap_or((0, 0));
    let start = pos.saturating_sub(before_ctx).min(chars.len());
    let end = pos.saturating_add(tok_len).saturating_add(after_ctx).min(chars.len());
    let mut s: String = chars[start..end].iter().collect();
    if start > 0 {
        s.insert(0, '…');
    }
    if end < chars.len() {
        s.push('…');
    }
    s
}

fn normalize_browser_color(color: Option<&str>) -> String {
    match color.map(str::trim).unwrap_or("") {
        "blue" | "green" | "orange" | "purple" | "rose" | "teal" => color.unwrap().trim().to_string(),
        _ => "blue".to_string(),
    }
}

fn url_host_label(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host = after_scheme.split('/').next().unwrap_or("").trim();
    (!host.is_empty()).then(|| truncate(host, 40))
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
