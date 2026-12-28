//! Adapters for each AI coding tool. Each adapter is a tokio task that owns the tool's child process,
//! receives commands on `rx`, and translates tool output into unified events for the `Emitter`.

pub mod acp;
pub mod pty;
pub(crate) mod qoder_tasks;
pub use crate::agents::claude::adapter as claude;
pub use crate::agents::codex::adapter as codex;
pub use crate::agents::pi::adapter as pi;

use crate::hub::Emitter;
use yi_proto::{AgentId, QuestionAnswer, SessionMode, ToolKind};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc;

/// Tells the model in chat mode how to show diagrams, media, and interactive animations: Yi Console renders Markdown embeds in replies.
/// Claude gets it via `--append-system-prompt`, Codex via `developerInstructions`; ACP has no system prompt entry point, so it's not added
pub const IMAGE_HINT: &str = "Your replies are shown in the Yi Console app, which renders Markdown. \
To show the user an image, video, or audio file on this machine (a screenshot, chart, recording, or generated media), \
embed it with Markdown image syntax and its absolute path, e.g. ![chart](/abs/path/chart.png) or ![demo](/abs/path/demo.mp4); \
wrap a path containing spaces in angle brackets: ![demo](</abs/path/my demo.mp4>). \
For flowcharts and other supported diagrams, use fenced code blocks with the language mermaid; \
Yi Console renders them inline. Start with the diagram type, use plain text labels, close the code fence, \
and omit configuration directives, HTML, external resources, click actions and custom style statements. \
Only when the user explicitly asks for an interactive animation, live visualization, or runnable UI prototype, \
use a closed fenced code block with `html preview` or `svg preview` (prefer self-contained code without external network dependencies); \
keep ordinary HTML/SVG code examples in plain `html` / `svg` fences.";

/// Everything we add to the system prompt of Claude (`--append-system-prompt`) and Codex (`developerInstructions`)
pub fn system_text(spec: &StartSpec) -> String {
    let mut s = format!(
        "{}{}{}",
        IMAGE_HINT,
        crate::computer_use::model_hint(&spec.extra_args),
        crate::browser::model_hint(&spec.extra_args)
    );
    if let Some(m) = &spec.memory_prompt {
        s.push_str("\n\n");
        s.push_str(m);
    }
    if let Some(c) = &spec.client_mcp_instructions {
        if !c.trim().is_empty() {
            s.push_str("\n\n");
            s.push_str(c);
        }
    }
    if let Some(p) = &spec.system_prompt {
        s.push_str("\n\n");
        s.push_str(p);
    }
    s
}

/// ACP tools take no system prompt: the session's appended prompt goes with the first prompt of a new tool session
pub fn acp_system_notice(spec: &StartSpec) -> Option<String> {
    acp_system_reminder(spec).filter(|_| spec.system_notice)
}

/// The session's appended system prompt as sent in a prompt, whether or not this tool session has seen it
pub fn acp_system_reminder(spec: &StartSpec) -> Option<String> {
    spec.system_prompt
        .as_ref()
        .map(|p| format!("<system-reminder>\n{p}\n</system-reminder>"))
}

/// ACP tools: host personal memory L0 snapshot, sent on a fresh tool session and re-armed after compaction
pub fn acp_memory_notice(spec: &StartSpec) -> Option<String> {
    acp_memory_reminder(spec).filter(|_| spec.memory_notice)
}

/// The session's personal memory L0 snapshot wrapped as a system reminder for ACP prompts
pub fn acp_memory_reminder(spec: &StartSpec) -> Option<String> {
    spec.memory_prompt
        .as_ref()
        .map(|p| format!("<system-reminder>\n{p}\n</system-reminder>"))
}

/// ACP tools: Client MCP capability instructions, sent on a fresh tool session and re-armed after compaction
pub fn acp_client_mcp_notice(spec: &StartSpec) -> Option<String> {
    acp_client_mcp_reminder(spec).filter(|_| spec.client_mcp_notice)
}

/// Client MCP capability instructions wrapped as a system reminder for ACP prompts
pub fn acp_client_mcp_reminder(spec: &StartSpec) -> Option<String> {
    spec.client_mcp_instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|p| format!("<system-reminder>\n{p}\n</system-reminder>"))
}

/// The tool's turn failed because the account's usage limit is used up. The hub decides whether and when to continue automatically.
/// Adapters for other tools only need to emit this before `TurnEnd` to get automatic continue (`resets_at` ms; None lets the hub ask the quota probe)
pub fn limit_hit(resets_at: Option<i64>, limit: Option<String>) -> yi_proto::EventBody {
    yi_proto::EventBody::RateLimit { phase: "hit".into(), resets_at, limit, resume_at: None, reason: None }
}

/// Fallback when the tool gives no structured signal: Claude "You've hit your limit · resets 3pm",
/// "Claude AI usage limit reached|<epoch>" from older versions, Codex "You’ve hit your usage limit. Try again at …"
pub fn is_usage_limit_text(msg: &str) -> bool {
    let m = msg.to_lowercase().replace('’', "'");
    m.contains("you've hit your") && m.contains("limit") || m.contains("usage limit reached")
}

/// One piece of user input
#[derive(Debug, Clone)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<PromptImage>,
}

#[derive(Debug, Clone)]
pub struct PromptImage {
    pub mime_type: String,
    /// File already saved in yi-agentd's data directory (Codex reads it by path)
    pub path: PathBuf,
    /// base64 (inlined directly for Claude and ACP)
    pub data: String,
}

#[derive(Debug)]
pub enum AdapterCmd {
    Send(Prompt),
    /// Switch model, effective next turn
    SetModel(String),
    /// Set a supported ACP model parameter without restarting the process
    SetModelConfig { id: String, value: String },
    /// Thinking level; an empty string restores the tool's default
    SetEffort(String),
    /// Switch permission mode (default / acceptEdits / plan / bypass)
    SetPermissionMode(String),
    Interrupt,
    /// Stop a background task
    StopTask(String),
    /// Answer an approval; for question requests option_id is answer / skip and the content is in answers
    Permission { request_id: String, option_id: String, answers: Vec<QuestionAnswer> },
    Kill,
    PtyInput(Vec<u8>),
    PtyResize { cols: u16, rows: u16 },
}

#[derive(Debug, Clone)]
pub struct StartSpec {
    /// Canonical v2 AI agent id (`"claude"`, `"acp:<slug>"`, or open built-in id); `None` for non-AI sessions (`shell`/`files`/`browser`).
    pub agent: Option<AgentId>,
    pub tool: ToolKind,
    pub mode: SessionMode,
    pub cwd: PathBuf,
    /// Tool-side session id; resumes when set
    pub resume: Option<String>,
    /// Whether history replayed by the tool on resume is recorded in the event log (true when importing history)
    pub replay: bool,
    /// During replay, skip this many user messages (with their replies) before recording: switching back to chat only records what was said in the terminal
    pub replay_skip: usize,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub model_config_options: Vec<yi_proto::ModelConfigOption>,
    /// default / acceptEdits / bypass / plan
    pub permission_mode: String,
    pub command: Option<String>,
    pub program: PathBuf,
    pub extra_args: Vec<String>,
    /// Session-scoped stdio servers supplied through ACP, separate from CLI arguments.
    pub mcp_servers: Vec<serde_json::Value>,
    pub mcp_fingerprint: String,
    /// MCP servers whose tools are preapproved (client MCP servers: Claude gets `--allowedTools mcp__<name>__*`)
    pub allow_mcp: Vec<String>,
    /// The session's appended system prompt (chat mode of AI tools)
    pub system_prompt: Option<String>,
    /// ACP tools: send `system_prompt` with the first prompt of this launch
    pub system_notice: bool,
    /// Host personal long-term memory L0 snapshot (launch-time only; excluded from launch fingerprint)
    pub memory_prompt: Option<String>,
    /// ACP tools: send `memory_prompt` with the first prompt of a new tool session
    pub memory_notice: bool,
    /// Capability instructions collected from built-in (`yi_console`) and mounted Client MCP servers (launch-time only; excluded from launch fingerprint)
    pub client_mcp_instructions: Option<String>,
    /// ACP tools: send `client_mcp_instructions` with the first prompt of a new tool session (and re-arm after compaction)
    pub client_mcp_notice: bool,
    pub cols: u16,
    pub rows: u16,
    /// Run terminal mode inside this tmux session (so it survives daemon restarts)
    pub tmux: Option<String>,
    /// Session id preassigned (--session-id) when terminal mode starts a new Claude session; later restarts --resume it
    pub session_id: Option<String>,
    /// Resolved account environment overrides
    pub env: std::collections::BTreeMap<String, String>,
    /// Conflicting environment variables to unset for the spawned process
    pub env_unset: Vec<String>,
    /// The account `env` was built from (`None` = the system login): what the process's reports belong to
    pub account_id: Option<String>,
    /// Profile-local data/config directory when isolated
    #[allow(dead_code)]
    pub data_dir: Option<PathBuf>,
    /// Explicit ACP authenticate methodId (e.g. "gemini-api-key" for Antigravity API Key)
    pub auth_method: Option<String>,
    /// Compact `<yi-account-handoff>` summary if cross-account native resume falls back to fresh session
    pub account_handoff: Option<String>,
    /// Fork from `resume` into a new native provider session (side chat native fork: Claude `--fork-session`, Codex `thread/fork`)
    pub fork_session: bool,
    /// Full portable `<yi-side-context>` digest used if native fork fails and falls back to a fresh session
    pub fork_fallback_handoff: Option<String>,
    /// Selected custom ACP agent id when `tool == ToolKind::Acp`
    pub acp_agent_id: Option<String>,
    /// Snapshot display name for `ToolKind::Acp`
    pub acp_agent_name: Option<String>,
    /// Custom login hint command for `ToolKind::Acp`
    pub acp_login_hint: Option<String>,
    /// Whether to pass MCP servers to a custom ACP agent (default true)
    pub acp_pass_mcp: bool,
    /// Advanced bypass-mode args for `ToolKind::Acp`
    pub acp_bypass_args: Vec<String>,
    /// Advanced bypass-mode env overrides for `ToolKind::Acp`
    pub acp_bypass_env: std::collections::BTreeMap<String, String>,
    /// Human-readable agent display name for elicitations and diagnostics.
    pub display_name: String,
    /// Sample descendant PIDs of the PTY process tree so terminal tracking can match lockfiles.
    pub sample_process_tree: bool,
}

/// Start a session adapter using `AgentRegistry` (zero concrete agent matching).
pub fn start_with_registry(
    registry: &crate::agents::AgentRegistry,
    settings: &yi_proto::DaemonSettings,
    spec: StartSpec,
    em: Emitter,
    rx: mpsc::UnboundedReceiver<AdapterCmd>,
) {
    if spec.mode == SessionMode::Terminal || (spec.tool == ToolKind::Shell && spec.agent.is_none()) {
        pty::start_with_registry(registry, settings, spec, em, rx);
        return;
    }
    let resolved = spec
        .agent
        .as_ref()
        .and_then(|id| registry.resolve(id, settings))
        .or_else(|| registry.resolve_legacy(spec.tool, spec.acp_agent_id.as_deref(), settings));
    if let Some(agent) = resolved {
        agent.start_structured(spec, em, rx);
    } else if spec.tool.has_process() || spec.agent.is_some() {
        let name = spec
            .agent
            .as_ref()
            .map(|id| id.as_str().to_string())
            .or_else(|| spec.acp_agent_id.clone())
            .unwrap_or_else(|| spec.tool.as_str().to_string());
        em.exited_coded(
            yi_proto::ErrorDetail::new("session.unknownTool")
                .param("tool", name.as_str())
                .param("agent", name.as_str()),
            format!("AI agent is not registered or was removed: {name}"),
        );
    }
}

/// On Windows, npm-installed tools are .cmd scripts that can't be launched with CreateProcess directly and must go through cmd /c
pub fn std_command(program: &Path, args: &[String]) -> std::process::Command {
    let is_script = program
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
        .unwrap_or(false);
    let mut c = if cfg!(windows) && is_script {
        let mut c = std::process::Command::new("cmd");
        c.arg("/c").arg(program);
        c
    } else {
        std::process::Command::new(program)
    };
    crate::tools::apply_effective_env(&mut c);
    c.args(args);
    c
}

/// Maximum number of bytes retained per diagnostic stderr line while still draining the rest of
/// the line to `\n` so the child never hits `SIGPIPE`/`EPIPE`.
const MAX_STDERR_LINE_BYTES: usize = 16 * 1024;

/// Bounded capacity of the async stdin writer channel so large JSON frames (e.g. base64 images)
/// never block adapter `select!` loops while stdout is simultaneously draining.
const STDIN_QUEUE_CAPACITY: usize = 64;

/// Line reader that decodes non-UTF-8 bytes lossily instead of aborting on `InvalidData`.
/// Cancellation-safe: partial bytes stay buffered in `self.buf` across cancelled `tokio::select!` branches.
pub struct LossyLines<R> {
    reader: R,
    buf: Vec<u8>,
}

impl<R> LossyLines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Vec::new(),
        }
    }
}

impl<R: AsyncBufRead + Unpin> LossyLines<R> {
    pub async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        let n = self.reader.read_until(b'\n', &mut self.buf).await?;
        if n == 0 && self.buf.is_empty() {
            return Ok(None);
        }
        if self.buf.last() == Some(&b'\n') {
            self.buf.pop();
            if self.buf.last() == Some(&b'\r') {
                self.buf.pop();
            }
        }
        let bytes = std::mem::take(&mut self.buf);
        let line = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        };
        Ok(Some(line))
    }
}

/// Read one `\n`-delimited line lossily, retaining at most `max_bytes` while still draining any
/// remaining bytes up to `\n` or EOF so diagnostic stderr streams never close early or OOM.
async fn read_lossy_capped_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    buf.clear();
    let mut saw_any = false;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            break;
        }
        saw_any = true;
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos.min(max_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&avail[..take]);
            reader.consume(pos + 1);
            break;
        }
        let take = avail.len().min(max_bytes.saturating_sub(buf.len()));
        buf.extend_from_slice(&avail[..take]);
        let len = avail.len();
        reader.consume(len);
    }
    if !saw_any {
        return Ok(None);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(buf).into_owned()))
}

/// A child process that talks line-delimited JSON
pub struct JsonProc {
    pub child: Child,
    stdin_tx: Option<mpsc::Sender<Vec<u8>>>,
    pub stdout: LossyLines<BufReader<ChildStdout>>,
    pub stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    /// The child's whole process tree; killing only `child` would orphan node.exe behind a `cmd /c tool.cmd` shim.
    /// Dropping it (session ended, probe done, daemon shutting down) kills whatever is still running in the tree
    tree: crate::proctree::Tree,
}

impl JsonProc {
    #[allow(dead_code)]
    pub fn spawn(program: &Path, args: &[String], cwd: &Path) -> std::io::Result<JsonProc> {
        Self::spawn_with_env(program, args, cwd, &Default::default(), &[])
    }

    pub fn spawn_with_env(
        program: &Path,
        args: &[String],
        cwd: &Path,
        env_set: &std::collections::BTreeMap<String, String>,
        env_unset: &[String],
    ) -> std::io::Result<JsonProc> {
        let mut cmd: Command = std_command(program, args).into();
        for k in env_unset {
            cmd.env_remove(k);
        }
        for (k, v) in env_set {
            cmd.env(k, v);
        }
        cmd.current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW, so no console window pops up in service mode
            cmd.creation_flags(0x0800_0000);
        }
        crate::proctree::prepare(&mut cmd);
        let mut child = crate::proctree::spawn(cmd)?;
        let tree = crate::proctree::Tree::attach(&child);
        let mut stdin = child.stdin.take().expect("stdin");
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(STDIN_QUEUE_CAPACITY);
        tokio::spawn(async move {
            while let Some(bytes) = stdin_rx.recv().await {
                if stdin.write_all(&bytes).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
            drop(stdin);
        });
        let stdout = LossyLines::new(BufReader::new(child.stdout.take().expect("stdout")));
        let stderr = child.stderr.take().expect("stderr");
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let t2 = tail.clone();
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            while let Ok(Some(l)) =
                read_lossy_capped_line(&mut reader, &mut buf, MAX_STDERR_LINE_BYTES).await
            {
                let mut t = t2.lock().unwrap();
                t.push_back(l);
                if t.len() > 30 {
                    t.pop_front();
                }
            }
        });
        Ok(JsonProc {
            child,
            stdin_tx: Some(stdin_tx),
            stdout,
            stderr_tail: tail,
            stderr_task: Some(stderr_task),
            tree,
        })
    }

    pub async fn send(&mut self, v: &serde_json::Value) -> std::io::Result<()> {
        let mut s = serde_json::to_string(v)?;
        s.push('\n');
        let Some(tx) = self.stdin_tx.as_ref() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "child stdin closed",
            ));
        };
        tx.send(s.into_bytes()).await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "child stdin closed")
        })
    }

    pub fn stderr_tail_snapshot(&self) -> Vec<String> {
        self.stderr_tail.lock().unwrap().iter().cloned().collect()
    }

    /// Wait for the process to exit; returns an error message for the user (None on a normal exit)
    pub async fn finish(self, killed: bool) -> Option<String> {
        self.finish_with_timeout(killed, std::time::Duration::from_secs(5))
            .await
    }

    async fn finish_with_timeout(
        mut self,
        killed: bool,
        wait_timeout: std::time::Duration,
    ) -> Option<String> {
        if killed {
            self.tree.kill();
            let _ = self.child.start_kill();
        }
        // Drop the sender so the writer task flushes any queued frames and closes ChildStdin (EOF).
        drop(self.stdin_tx.take());
        let (status, timed_out, wait_err) =
            match tokio::time::timeout(wait_timeout, self.child.wait()).await {
                Ok(Ok(s)) => (Some(s), false, None),
                Ok(Err(e)) => {
                    self.tree.kill();
                    let _ = self.child.start_kill();
                    (None, false, Some(e))
                }
                Err(_) => {
                    self.tree.kill();
                    let _ = self.child.start_kill();
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(200),
                        self.child.wait(),
                    )
                    .await;
                    (None, true, None)
                }
            };
        if killed {
            return None;
        }
        if matches!(status, Some(s) if s.success()) {
            return None;
        }
        if let Some(handle) = self.stderr_task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(100), handle).await;
        }
        let tail = self.stderr_tail_snapshot();
        let suffix = if tail.is_empty() {
            String::new()
        } else {
            format!("\n{}", tail.join("\n"))
        };
        if let Some(s) = status {
            Some(format!("Process exited ({s}){suffix}"))
        } else if timed_out {
            Some(format!(
                "Process did not exit cleanly after EOF (timed out){suffix}"
            ))
        } else if let Some(e) = wait_err {
            Some(format!("Failed to wait for process ({e}){suffix}"))
        } else {
            None
        }
    }
}

/// Compress a tool call's input into a one-line title (supports Claude, Codex, and Antigravity schemas).
pub fn summarize_input(name: &str, input: &serde_json::Value) -> String {
    let s = |k: &str| {
        input
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let any_s = |keys: &[&str]| keys.iter().find_map(|k| s(k));
    let pos_u64 = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| input.get(*k).and_then(|v| v.as_u64()).filter(|&n| n > 0))
    };
    let with_lines = |base: String| {
        let start = pos_u64(&["StartLine", "start_line"]);
        let end = pos_u64(&["EndLine", "end_line"]);
        match (start, end) {
            (Some(a), Some(b)) if b >= a => format!("{base} :{a}-{b}"),
            (Some(a), None) => format!("{base} :{a}"),
            (None, Some(b)) => format!("{base} :1-{b}"),
            _ => base,
        }
    };
    let lower = name.trim().to_ascii_lowercase();
    let t = match lower.as_str() {
        "bash" | "shell" | "powershell" | "run_command" | "command_execution" | "commandexecution" => {
            any_s(&["command", "CommandLine", "cmd", "toolSummary"])
        }
        "read" | "read_file" | "view_file" | "notebookread" => {
            any_s(&["file_path", "Path", "path", "AbsolutePath", "notebook_path"]).map(with_lines)
        }
        "write" | "write_file" | "write_to_file" | "edit" | "edit_file" | "multiedit" | "notebookedit"
        | "replace_file_content" | "multi_replace_file_content" | "file_change" | "filechange" => {
            any_s(&["file_path", "Path", "path", "TargetFile", "notebook_path"])
        }
        "grep" | "grep_search" | "search" => any_s(&["pattern", "Query", "query"]),
        "glob" | "find_by_name" => any_s(&["pattern", "Pattern", "query", "SearchDirectory"]),
        "ls" | "list_dir" => any_s(&["DirectoryPath", "path", "Path"]),
        "webfetch" | "read_url_content" => any_s(&["url", "Url"]),
        "websearch" | "web_search" | "search_web" => any_s(&["query", "Query"]),
        "task" | "agent" | "invoke_subagent" | "spawn_agent" => {
            any_s(&["description", "Role", "prompt", "Prompt"])
        }
        "send_message" => any_s(&["Message", "message", "Recipient", "recipient"]),
        "todowrite" | "update_steps" => Some("Update task list".into()),
        _ => any_s(&[
            "command",
            "CommandLine",
            "file_path",
            "Path",
            "TargetFile",
            "path",
            "DirectoryPath",
            "pattern",
            "Pattern",
            "query",
            "Query",
            "url",
            "Url",
            "description",
            "toolSummary",
        ]),
    };
    let t = t.unwrap_or_else(|| {
        let compact = input.to_string();
        if compact == "{}" || compact == "null" {
            String::new()
        } else {
            compact
        }
    });
    crate::util::truncate(&t.replace('\n', " "), 200)
}

/// The two buttons of a question request: kind isn't allow_* / reject_*, so phone notifications don't show "Allow / Deny"
pub fn question_options() -> Vec<yi_proto::PermissionOption> {
    vec![
        yi_proto::PermissionOption {
            id: yi_proto::QUESTION_ANSWER.into(),
            label: "Submit".into(),
            kind: "answer".into(),
            label_key: Some("perm.submit".into()),
        },
        yi_proto::PermissionOption {
            id: yi_proto::QUESTION_SKIP.into(),
            label: "Skip".into(),
            kind: "skip".into(),
            label_key: Some("perm.skip".into()),
        },
    ]
}

/// Validate a subagent / background task identifier before using it in disk path lookups.
/// Restricts characters to `[A-Za-z0-9._-]` (rejecting `:`, `/`, `\`, spaces, `.`, and `..`) so
/// `Path::join` cannot traverse directories or switch Windows drive prefixes (e.g. `C:foo`).
pub fn is_valid_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Emit a structured background-task status notice (used by Claude, Codex, and Antigravity).
pub fn bg_task_event(status: &str, what: &str, subagent: bool) -> yi_proto::EventBody {
    bg_task_event_with_id(status, what, subagent, None)
}

/// Emit a structured background-task status notice optionally tagged with `taskId` for historical replay.
pub fn bg_task_event_with_id(status: &str, what: &str, subagent: bool, task_id: Option<&str>) -> yi_proto::EventBody {
    let (key, label) = match status {
        "completed" => ("bgTask.completed", "Background task completed"),
        "failed" => ("bgTask.failed", "Background task failed"),
        "stopped" | "killed" => ("bgTask.stopped", "Background task stopped"),
        other => {
            let text = if subagent {
                format!("Background task {other}: subagent {what}")
            } else {
                format!("Background task {other}: {what}")
            };
            let mut detail = yi_proto::ErrorDetail::new("bgTask.other")
                .param("status", other)
                .param("what", what)
                .param("subagent", subagent);
            if let Some(tid) = task_id.filter(|s| !s.is_empty()) {
                detail = detail.param("taskId", tid);
            }
            return yi_proto::EventBody::system_coded(detail, text);
        }
    };
    let text = if subagent {
        format!("{label}: subagent {what}")
    } else {
        format!("{label}: {what}")
    };
    let mut detail = yi_proto::ErrorDetail::new(key)
        .param("what", what)
        .param("subagent", subagent);
    if let Some(tid) = task_id.filter(|s| !s.is_empty()) {
        detail = detail.param("taskId", tid);
    }
    yi_proto::EventBody::system_coded(detail, text)
}

/// Write one question's answer as text: the selected option names plus any free text
pub fn answer_text(q: &yi_proto::Question, answers: &[QuestionAnswer]) -> String {
    let Some(a) = answers.iter().find(|a| a.question_id == q.id) else {
        return String::new();
    };
    let mut parts: Vec<String> = a
        .selected
        .iter()
        .map(|id| q.options.iter().find(|o| &o.id == id).map(|o| o.label.clone()).unwrap_or_else(|| id.clone()))
        .collect();
    if !a.text.trim().is_empty() {
        parts.push(a.text.trim().to_string());
    }
    parts.join(", ")
}

#[cfg(test)]
mod chaos_tests;

#[cfg(test)]
mod tests {
    use super::summarize_input;
    use serde_json::json;

    #[test]
    fn summarize_input_handles_antigravity_codex_and_claude_schemas() {
        // Antigravity read_file with ByteOffset + EndLine + PascalCase Path
        assert_eq!(
            summarize_input(
                "read_file",
                &json!({
                    "ByteOffset": 46080,
                    "EndLine": 60,
                    "Path": "/repo/docs/internals/sessions.md"
                })
            ),
            "/repo/docs/internals/sessions.md :1-60"
        );
        assert_eq!(
            summarize_input(
                "read_file",
                &json!({
                    "StartLine": 15,
                    "EndLine": 80,
                    "Path": "/repo/crates/proto/src/lib.rs"
                })
            ),
            "/repo/crates/proto/src/lib.rs :15-80"
        );
        // Antigravity run_command / grep_search / find_by_name / list_dir / edit_file
        assert_eq!(
            summarize_input(
                "run_command",
                &json!({ "CommandLine": "git status -s", "toolSummary": "Git status" })
            ),
            "git status -s"
        );
        assert_eq!(
            summarize_input("grep_search", &json!({ "Query": "summarize_input" })),
            "summarize_input"
        );
        assert_eq!(
            summarize_input("find_by_name", &json!({ "Pattern": "*.rs" })),
            "*.rs"
        );
        assert_eq!(
            summarize_input("list_dir", &json!({ "DirectoryPath": "/repo/crates" })),
            "/repo/crates"
        );
        assert_eq!(
            summarize_input("edit_file", &json!({ "Path": "/repo/app/src/BgTasks.tsx" })),
            "/repo/app/src/BgTasks.tsx"
        );
        // Claude and Codex tool schemas
        assert_eq!(
            summarize_input("Read", &json!({ "file_path": "/repo/README.md" })),
            "/repo/README.md"
        );
        assert_eq!(
            summarize_input("command_execution", &json!({ "command": "cargo test" })),
            "cargo test"
        );
        assert_eq!(summarize_input("update_steps", &json!({ "steps": [] })), "Update task list");
    }

    #[test]
    fn system_text_and_acp_client_mcp_helpers_deliver_instructions() {
        let mut spec = super::StartSpec {
            agent: Some(yi_proto::AgentId::builtin("claude")),
            tool: yi_proto::ToolKind::Claude,
            mode: yi_proto::SessionMode::Structured,
            cwd: std::path::PathBuf::from("/tmp"),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: std::path::PathBuf::from("claude"),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: Some("Custom system rule.".into()),
            system_notice: true,
            memory_prompt: Some("<yi-memory>L0</yi-memory>".into()),
            memory_notice: true,
            client_mcp_instructions: Some("Store artifacts in yi_notes.".into()),
            client_mcp_notice: true,
            cols: 80,
            rows: 24,
            tmux: None,
            session_id: None,
            env: Default::default(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: true,
            acp_bypass_args: vec![],
            acp_bypass_env: Default::default(),
            display_name: "Claude".into(),
            sample_process_tree: false,
        };
        let sys = super::system_text(&spec);
        assert!(sys.contains("<yi-memory>L0</yi-memory>"));
        assert!(sys.contains("Store artifacts in yi_notes."));
        assert!(sys.contains("Custom system rule."));

        assert_eq!(
            super::acp_client_mcp_reminder(&spec).as_deref(),
            Some("<system-reminder>\nStore artifacts in yi_notes.\n</system-reminder>")
        );
        assert!(super::acp_client_mcp_notice(&spec).is_some());

        spec.client_mcp_notice = false;
        assert!(super::acp_client_mcp_notice(&spec).is_none());
        assert!(super::acp_client_mcp_reminder(&spec).is_some());

        spec.client_mcp_instructions = Some("   ".into());
        assert!(super::acp_client_mcp_reminder(&spec).is_none());
    }

    #[tokio::test]
    async fn lossy_lines_decodes_invalid_utf8_crlf_and_preserves_partial_on_cancel() {
        use tokio::io::{AsyncWriteExt, BufReader};

        let raw: &[u8] = b"\xff\xfe\nok\r\n\ntail\x80";
        let mut lines = super::LossyLines::new(BufReader::new(std::io::Cursor::new(raw)));
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("\u{FFFD}\u{FFFD}"));
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ok"));
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some(""));
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("tail\u{FFFD}"));
        assert_eq!(lines.next_line().await.unwrap(), None);

        // Verify cancellation safety across partial reads (matching tokio::select! usage).
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut duplex_lines = super::LossyLines::new(BufReader::new(reader));
        writer.write_all(b"partial").await.unwrap();
        let pending = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            duplex_lines.next_line(),
        )
        .await;
        assert!(pending.is_err(), "incomplete line must stay pending until delimiter");
        writer.write_all(b"-\xff\r\n").await.unwrap();
        drop(writer);
        assert_eq!(
            duplex_lines.next_line().await.unwrap().as_deref(),
            Some("partial-\u{FFFD}")
        );
        assert_eq!(duplex_lines.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn read_lossy_capped_line_survives_invalid_utf8_and_caps_overlong_lines() {
        let raw: &[u8] = b"bad \xff\xfe bytes\n1234567890abcdef\nafter\r\n";
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(raw));
        let mut buf = Vec::new();
        assert_eq!(
            super::read_lossy_capped_line(&mut reader, &mut buf, 16)
                .await
                .unwrap()
                .as_deref(),
            Some("bad \u{FFFD}\u{FFFD} bytes")
        );
        assert_eq!(
            super::read_lossy_capped_line(&mut reader, &mut buf, 8)
                .await
                .unwrap()
                .as_deref(),
            Some("12345678")
        );
        assert_eq!(
            super::read_lossy_capped_line(&mut reader, &mut buf, 16)
                .await
                .unwrap()
                .as_deref(),
            Some("after")
        );
        assert_eq!(
            super::read_lossy_capped_line(&mut reader, &mut buf, 16)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn json_proc_handles_non_utf8_stdout_and_stderr_without_sigpipe() {
        #[cfg(unix)]
        let (prog, args) = (
            std::path::Path::new("sh"),
            vec![
                "-c".to_string(),
                r#"printf 'bad \377\376\n' >&2; printf 'after\n' >&2; printf '\377\376\n{"ok":true}\n'"#
                    .to_string(),
            ],
        );
        #[cfg(windows)]
        let (prog, args) = (
            std::path::Path::new("powershell"),
            vec![
                "-NoProfile".to_string(),
                "-InputFormat".to_string(),
                "None".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                "$e=[Console]::OpenStandardError(); $eb=[byte[]]@(98,97,100,32,255,254,10,97,102,116,101,114,10); $e.Write($eb,0,$eb.Length); $e.Flush(); $o=[Console]::OpenStandardOutput(); $ob=[byte[]]@(255,254,10,123,34,111,107,34,58,116,114,117,101,125,10); $o.Write($ob,0,$ob.Length); $o.Flush()"
                    .to_string(),
            ],
        );

        let mut p = super::JsonProc::spawn(prog, &args, &std::env::temp_dir()).unwrap();
        let line1 = p.stdout.next_line().await.unwrap().unwrap();
        assert_eq!(line1, "\u{FFFD}\u{FFFD}");
        let line2 = p.stdout.next_line().await.unwrap().unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&line2).unwrap(), json!({"ok": true}));
        assert_eq!(p.stdout.next_line().await.unwrap(), None);

        let tail_arc = p.stderr_tail.clone();
        assert_eq!(p.finish(false).await, None, "child must exit cleanly without SIGPIPE");

        // Wait briefly for the background stderr drain task to record the final line.
        let mut captured = Vec::new();
        for _ in 0..50 {
            captured = tail_arc.lock().unwrap().iter().cloned().collect();
            if captured.iter().any(|l| l == "after") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            captured.iter().any(|l| l.contains("bad \u{FFFD}\u{FFFD}")),
            "stderr tail should decode invalid UTF-8 lossily: {captured:?}"
        );
        assert!(
            captured.iter().any(|l| l == "after"),
            "stderr drain must continue past invalid UTF-8 bytes: {captured:?}"
        );
    }

    #[tokio::test]
    async fn json_proc_stdin_writer_delivers_json_and_closes_cleanly_on_eof() {
        #[cfg(unix)]
        let (prog, args) = (
            std::path::Path::new("sh"),
            vec![
                "-c".to_string(),
                r#"while IFS= read -r line; do printf '%s\n' "$line"; done"#.to_string(),
            ],
        );
        #[cfg(windows)]
        let (prog, args) = (
            std::path::Path::new("powershell"),
            vec![
                "-NoProfile".to_string(),
                "-InputFormat".to_string(),
                "None".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                "while ($null -ne ($line=[Console]::In.ReadLine())) { [Console]::Out.WriteLine($line); [Console]::Out.Flush() }"
                    .to_string(),
            ],
        );

        let mut p = super::JsonProc::spawn(prog, &args, &std::env::temp_dir()).unwrap();
        p.send(&json!({"echo": 42})).await.unwrap();
        let line1 = p.stdout.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line1).unwrap(),
            json!({"echo": 42})
        );
        p.send(&json!({"echo": 43})).await.unwrap();
        let line2 = p.stdout.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line2).unwrap(),
            json!({"echo": 43})
        );
        // Process remains blocked reading stdin until finish(false) closes the writer channel (EOF).
        assert_eq!(p.finish(false).await, None);
    }

    #[tokio::test]
    async fn json_proc_finish_reports_timeout_error_with_stderr_tail() {
        #[cfg(unix)]
        let (prog, args) = (
            std::path::Path::new("sh"),
            vec![
                "-c".to_string(),
                r#"printf 'hanging\n' >&2; printf 'ready\n'; exec sleep 30"#.to_string(),
            ],
        );
        #[cfg(windows)]
        let (prog, args) = (
            std::path::Path::new("powershell"),
            vec![
                "-NoProfile".to_string(),
                "-InputFormat".to_string(),
                "None".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                "$e=[Console]::OpenStandardError(); $eb=[byte[]]@(104,97,110,103,105,110,103,10); $e.Write($eb,0,$eb.Length); $e.Flush(); $o=[Console]::OpenStandardOutput(); $ob=[byte[]]@(114,101,97,100,121,10); $o.Write($ob,0,$ob.Length); $o.Flush(); Start-Sleep -Seconds 30"
                    .to_string(),
            ],
        );

        let mut p = super::JsonProc::spawn(prog, &args, &std::env::temp_dir()).unwrap();
        assert_eq!(p.stdout.next_line().await.unwrap().as_deref(), Some("ready"));
        for _ in 0..50 {
            if p.stderr_tail_snapshot().iter().any(|l| l == "hanging") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let err = p
            .finish_with_timeout(false, std::time::Duration::from_millis(250))
            .await
            .expect("unclean timeout exit must report an error");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(err.contains("hanging"), "stderr tail missing from timeout error: {err}");
    }
}
