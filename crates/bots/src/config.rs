//! Bot configuration (stored as JSON in `bots.config`), with defaults and validation.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use yi_proto::{error_codes, AppError};

/// Tools a Bot or task may use: the AI tools with MCP support, chat mode only
pub const AI_TOOLS: [&str; 7] = ["claude", "codex", "cursor", "kiro", "qoder", "codebuddy", "antigravity"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BotConfig {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    /// Where tasks run; the first one is the default
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    /// The Bot's own session
    pub bot: SessionSpec,
    #[serde(default)]
    pub task: TaskDefaults,
    /// Connector instance ids whose events this Bot handles
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Where reminders go: "app" plus connector instance ids with the notify capability
    #[serde(default = "default_notify")]
    pub notify: Vec<String>,
    #[serde(default)]
    pub mcp: McpChoice,
    #[serde(default)]
    pub accept: Accept,
    /// Connector events neither addressed to the Bot nor from an allow-listed sender
    #[serde(default)]
    pub ambient: Ambient,
    /// Who may make explicit requests, per connector instance
    #[serde(default)]
    pub allow: Vec<Allow>,
    #[serde(default)]
    pub budget: Budget,
    /// Scheduled instructions the Bot runs on its own
    #[serde(default)]
    pub routines: Vec<Routine>,
    /// Outgoing actions that wait for the owner (auto mode, turns the owner didn't start)
    #[serde(default)]
    pub approval: Approval,
    /// Connector events outside these hours wait until they start; None: always
    #[serde(default)]
    pub active_hours: Option<ActiveHours>,
    /// User layer of the prompt
    #[serde(default)]
    pub prompt: PromptSections,
    /// Structured per-scenario operating procedures (injected on demand per task)
    #[serde(default)]
    pub sops: Vec<Sop>,
    #[serde(default)]
    pub prompt_revision: u32,
    /// Compact the Bot session when its context use passes this percentage
    #[serde(default = "default_compact_at")]
    pub compact_at: u32,
}

fn default_notify() -> Vec<String> {
    vec!["app".into()]
}

fn default_compact_at() -> u32 {
    70
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub host: String,
    pub cwd: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub about: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSpec {
    pub host: String,
    /// Empty: `~/.yi-console/bots/<bot id>` on that host
    #[serde(default)]
    pub cwd: String,
    pub tool: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskDefaults {
    /// Default tool; `model` and `effort` apply to it only
    #[serde(default = "default_task_tool")]
    pub tool: String,
    /// Other tools the Bot may pick per task (`spawn_task.tool`), following the owner's prompt sections
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default = "default_task_mode")]
    pub permission_mode: String,
    /// Allow tasks to operate the host's desktop GUI when `spawn_task` passes `computer_use: true`
    #[serde(default)]
    pub computer_use: bool,
    #[serde(default = "default_max")]
    pub max_concurrent: u32,
    /// 0: no limit
    #[serde(default = "default_timeout")]
    pub timeout_minutes: u32,
    /// Days an ended task keeps its session (and a worktree with uncommitted changes); 0: forever
    #[serde(default = "default_keep_days")]
    pub keep_days: u32,
}

fn default_task_tool() -> String {
    "claude".into()
}
fn default_task_mode() -> String {
    "bypass".into()
}
fn yes() -> bool {
    true
}
fn default_max() -> u32 {
    3
}
fn default_timeout() -> u32 {
    120
}
fn default_keep_days() -> u32 {
    7
}

impl Default for TaskDefaults {
    fn default() -> Self {
        TaskDefaults {
            tool: default_task_tool(),
            tools: vec![],
            model: None,
            effort: None,
            account_id: None,
            permission_mode: default_task_mode(),
            computer_use: false,
            max_concurrent: default_max(),
            timeout_minutes: default_timeout(),
            keep_days: default_keep_days(),
        }
    }
}

/// Extra MCP servers (by name, from each host's own MCP list) for the Bot session and for tasks.
/// Host MCP servers are assigned per tool in the host's settings; this list is informational for now
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpChoice {
    #[serde(default)]
    pub bot: Vec<String>,
    #[serde(default)]
    pub task: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Accept {
    /// Events are recorded only
    Off,
    /// The Bot sees events and decides, but spawning tasks and replying are only recorded
    #[default]
    Observe,
    Auto,
}

/// What happens to connector events nobody addressed to the Bot, from senders not on the allow list (chatter in a
/// group the connector listens to in full). Follow-ups in a task's conversation go to the task either way.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Ambient {
    /// Recorded without waking the Bot; it can still read them with read_thread
    #[default]
    Record,
    /// Delivered to the Bot like any other event
    Deliver,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Allow {
    pub instance: String,
    #[serde(default)]
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Budget {
    /// 0: no limit
    #[serde(default)]
    pub tasks_per_day: u32,
    /// Tokens (Bot plus its tasks) per day before the owner is reminded once; 0: no reminder
    #[serde(default)]
    pub tokens_per_day: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Routine {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// Five-field cron expression, local time
    pub schedule: String,
    /// What to do on each run
    pub prompt: String,
    /// Optional SOP id to follow on each run
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sop_id: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn one() -> u32 {
    1
}

/// Persistent per-Bot SOP id & version watermark (`plugin_kv`: `bot:<id>` / `sop_history`).
/// Ensures deleted SOP ids are never reused for new SOPs and restored SOP ids advance strictly past prior versions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SopHistory {
    #[serde(default)]
    pub next_seq: u32,
    #[serde(default)]
    pub max_version: std::collections::HashMap<String, u32>,
}

impl SopHistory {
    pub fn record_sop_id(&mut self, id: &str, ver: u32) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        let ver = ver.max(1);
        self.max_version
            .entry(id.to_string())
            .and_modify(|v| *v = (*v).max(ver))
            .or_insert(ver);
        if let Some(n) = parse_auto_sop_seq(id) {
            self.next_seq = self.next_seq.max(n.saturating_add(1));
        }
    }
}

fn parse_auto_sop_seq(id: &str) -> Option<u32> {
    id.strip_prefix('s')?.parse::<u32>().ok().filter(|&n| n > 0)
}

/// Optional on-demand reference page attached to an SOP (fetched by tasks via `sop_get(id, reference)`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SopRef {
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub when: String,
    pub content: String,
}

/// A named per-scenario operating procedure: matched by `when`, injected into the spawned task on demand
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Sop {
    /// Stable id: kept if given, else numbered "s1", "s2", ...
    #[serde(default)]
    pub id: String,
    /// Monotonic version bumped whenever content changes (backward compatible: defaults to 1).
    #[serde(default = "one")]
    pub version: u32,
    /// Short display name (1..=40 chars), e.g. "Production bugfix" / "PR review"
    pub name: String,
    /// When this SOP applies (event pattern, request kind, or routine)
    pub when: String,
    /// How the task should execute (phases, repo vs worktree mode, tool preference)
    pub how: String,
    /// When the task MUST pause (`report(blocked)` with `options` & `details`) and ask the person
    #[serde(default)]
    pub ask_human: String,
    /// Verification & deliverable criteria checked by the Bot before letting the task reach `ready`
    #[serde(default)]
    pub delivery: String,
    /// Optional on-demand checklists or reference guides for specific stages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<SopRef>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl Default for Sop {
    fn default() -> Self {
        Self {
            id: String::new(),
            version: 1,
            name: String::new(),
            when: String::new(),
            how: String::new(),
            ask_human: String::new(),
            delivery: String::new(),
            references: Vec::new(),
            enabled: true,
        }
    }
}

impl Sop {
    /// Whether two SOPs have identical business content (ignoring monotonic `version`).
    pub fn content_eq(&self, other: &Sop) -> bool {
        self.name == other.name
            && self.when == other.when
            && self.how == other.how
            && self.ask_human == other.ask_human
            && self.delivery == other.delivery
            && self.references == other.references
            && self.enabled == other.enabled
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    /// Replies into conversations are drafted for approval
    #[serde(default)]
    pub reply: bool,
    /// Connector tool calls that change something are drafted for approval
    #[serde(default)]
    pub write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActiveHours {
    /// ISO weekdays, 1 = Monday; empty: every day
    #[serde(default)]
    pub days: Vec<u8>,
    /// "HH:MM"; an end before the start spans midnight
    pub start: String,
    pub end: String,
}

impl ActiveHours {
    fn minutes(s: &str) -> Option<u32> {
        let (h, m) = s.trim().split_once(':')?;
        let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    }

    pub fn check(&self) -> Result<()> {
        let (Some(s), Some(e)) = (Self::minutes(&self.start), Self::minutes(&self.end)) else {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.activeHoursFormat",
                "Active hours must use the HH:MM format",
            )
            .into());
        };
        if s == e {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.activeHoursSame",
                "Active hours start and end times cannot be the same",
            )
            .into());
        }
        if self.days.iter().any(|d| !(1..=7).contains(d)) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.activeHoursDays",
                "Active hours weekdays must be 1-7 (1 is Monday)",
            )
            .into());
        }
        Ok(())
    }

    /// Whether `at` falls inside the hours (a window spanning midnight belongs to the day it starts)
    pub fn contains(&self, at: chrono::NaiveDateTime) -> bool {
        use chrono::{Datelike, Timelike};
        let (Some(s), Some(e)) = (Self::minutes(&self.start), Self::minutes(&self.end)) else {
            return true;
        };
        let m = at.hour() * 60 + at.minute();
        let day = |d: chrono::NaiveDateTime| self.days.is_empty() || self.days.contains(&(d.weekday().number_from_monday() as u8));
        if s < e {
            day(at) && m >= s && m < e
        } else if m >= s {
            day(at)
        } else {
            m < e && day(at - chrono::Duration::days(1))
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PromptSections {
    /// What this Bot is responsible for and where it stops
    #[serde(default)]
    pub role: String,
    /// When and how to speak
    #[serde(default)]
    pub communication: String,
    /// What a finished result must include
    #[serde(default)]
    pub delivery: String,
}

impl BotConfig {
    /// Fill in what a new Bot gets by default, assigning non-reused SOP ids against `history`.
    pub fn normalize_with_sop_history(&mut self, history: &mut SopHistory) {
        self.id = self.id.trim().to_string();
        self.name = self.name.trim().to_string();
        if self.notify.is_empty() {
            self.notify = default_notify();
        }
        self.compact_at = self.compact_at.clamp(30, 95);
        self.task.max_concurrent = self.task.max_concurrent.clamp(1, 20);
        for w in &mut self.workspaces {
            w.cwd = w.cwd.trim().to_string();
            w.name = w.name.trim().to_string();
            w.about = w.about.trim().to_string();
        }
        self.bot.cwd = self.bot.cwd.trim().to_string();
        // Keep given ids (the first one wins), then number the rest
        let mut used = std::collections::HashSet::new();
        for r in &mut self.routines {
            r.name = r.name.trim().to_string();
            r.schedule = r.schedule.split_whitespace().collect::<Vec<_>>().join(" ");
            r.id = r.id.trim().to_string();
            r.sop_id = r.sop_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            if !r.id.is_empty() && !used.insert(r.id.clone()) {
                r.id.clear();
            }
        }
        for r in &mut self.routines {
            if r.id.is_empty() {
                r.id = (1..).map(|n| format!("r{n}")).find(|i| !used.contains(i)).unwrap();
                used.insert(r.id.clone());
            }
        }
        for id in history.max_version.keys() {
            if let Some(n) = parse_auto_sop_seq(id) {
                history.next_seq = history.next_seq.max(n.saturating_add(1));
            }
        }
        let mut used_sops = std::collections::HashSet::new();
        for s in &mut self.sops {
            s.id = s.id.trim().to_string();
            s.version = s.version.max(1);
            s.name = s.name.trim().to_string();
            s.when = s.when.trim().to_string();
            s.how = s.how.trim().to_string();
            s.ask_human = s.ask_human.trim().to_string();
            s.delivery = s.delivery.trim().to_string();
            let mut used_refs = std::collections::HashSet::new();
            for r in &mut s.references {
                r.title = r.title.trim().to_string();
                r.when = r.when.trim().to_string();
                r.content = r.content.trim().to_string();
                let sanitized: String = r
                    .slug
                    .trim()
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' { c } else { '-' })
                    .collect();
                let sanitized = sanitized.trim_matches(['-', '_']).to_string();
                r.slug = if !sanitized.is_empty() && used_refs.insert(sanitized.clone()) {
                    sanitized
                } else {
                    String::new()
                };
            }
            for r in &mut s.references {
                if r.slug.is_empty() {
                    r.slug = (1..).map(|n| format!("ref-{n}")).find(|k| !used_refs.contains(k)).unwrap();
                    used_refs.insert(r.slug.clone());
                }
            }
            if !s.id.is_empty() && !used_sops.insert(s.id.clone()) {
                s.id.clear();
            }
            if let Some(n) = parse_auto_sop_seq(&s.id) {
                history.next_seq = history.next_seq.max(n.saturating_add(1));
            }
        }
        for s in &mut self.sops {
            if s.id.is_empty() {
                let start = history.next_seq.max(1);
                let (n, next_id) = (start..)
                    .map(|n| (n, format!("s{n}")))
                    .find(|(_, cand)| !used_sops.contains(cand) && !history.max_version.contains_key(cand))
                    .unwrap();
                s.id = next_id;
                used_sops.insert(s.id.clone());
                history.next_seq = n.saturating_add(1);
            }
        }
        let mut seen = vec![self.task.tool.clone()];
        self.task.tools.retain(|t| !seen.contains(t) && {
            seen.push(t.clone());
            true
        });
    }

    /// Fill in what a new Bot gets by default
    pub fn normalize(&mut self) {
        let mut history = SopHistory::default();
        self.normalize_with_sop_history(&mut history);
    }

    /// Tools a task may use: the default first
    pub fn task_tools(&self) -> Vec<&str> {
        std::iter::once(self.task.tool.as_str()).chain(self.task.tools.iter().map(String::as_str)).collect()
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name.chars().count() > 40 {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.nameInvalid",
                "Bot name is required and must be at most 40 characters",
            )
            .into());
        }
        if !AI_TOOLS.contains(&self.bot.tool.as_str()) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.toolUnsupported",
                format!("Bots can only use AI tools that support MCP: {}", self.bot.tool),
            )
            .param("tool", self.bot.tool.as_str())
            .into());
        }
        if !AI_TOOLS.contains(&self.task.tool.as_str()) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.taskToolUnsupported",
                format!("Tasks can only use AI tools that support MCP: {}", self.task.tool),
            )
            .param("tool", self.task.tool.as_str())
            .into());
        }
        if let Some(t) = self.task.tools.iter().find(|t| !AI_TOOLS.contains(&t.as_str())) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.taskToolUnsupported",
                format!("Tasks can only use AI tools that support MCP: {t}"),
            )
            .param("tool", t.as_str())
            .into());
        }
        if self.bot.host.is_empty() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.hostRequired",
                "Select the host for this Bot",
            )
            .into());
        }
        for w in &self.workspaces {
            if w.host.is_empty() || w.cwd.is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.workspaceIncomplete",
                    "Each workspace requires both a host and a directory",
                )
                .into());
            }
        }
        for s in &self.sops {
            if s.name.is_empty() || s.name.chars().count() > 40 {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.sopNameInvalid",
                    "SOP name is required and must be at most 40 characters",
                )
                .into());
            }
            if s.when.is_empty() || s.how.is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.sopFieldsRequired",
                    format!("SOP \"{}\" requires both \"when\" and \"how\" fields", s.name),
                )
                .param("name", s.name.as_str())
                .into());
            }
            if s.references.len() > 12 {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.sopTooManyRefs",
                    format!("SOP \"{}\" can have at most 12 reference pages", s.name),
                )
                .param("name", s.name.as_str())
                .into());
            }
            for r in &s.references {
                if r.slug.is_empty()
                    || r.slug.len() > 48
                    || !r.slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
                {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.sopRefSlugInvalid",
                        format!("SOP \"{}\" has an invalid reference slug: {}", s.name, r.slug),
                    )
                    .param("name", s.name.as_str())
                    .param("slug", r.slug.as_str())
                    .into());
                }
                if r.title.chars().count() > 60 {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.sopRefTitleTooLong",
                        format!("Reference page titles in SOP \"{}\" must be at most 60 characters", s.name),
                    )
                    .param("name", s.name.as_str())
                    .into());
                }
                if r.content.trim().is_empty() || r.content.chars().count() > 8000 {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.sopRefContentInvalid",
                        format!("Reference page \"{}\" in SOP \"{}\" must be non-empty and at most 8000 characters", r.slug, s.name),
                    )
                    .param("name", s.name.as_str())
                    .param("slug", r.slug.as_str())
                    .into());
                }
            }
        }
        for r in &self.routines {
            if r.name.is_empty() || r.prompt.trim().is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.routineIncomplete",
                    "Each routine requires a name and an instruction",
                )
                .into());
            }
            if let Err(e) = crate::connectors::cron::Cron::parse(&r.schedule) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.routineScheduleInvalid",
                    format!("Routine \"{}\" has an invalid schedule: {e:#}", r.name),
                )
                .param("name", r.name.as_str())
                .param_cause("cause", yi_client::error_detail(&e), format!("{e:#}"))
                .into());
            }
            if let Some(sid) = r.sop_id.as_deref() {
                if !self.sops.iter().any(|s| s.id == sid) {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "bots.routineSopNotFound",
                        format!("Routine \"{}\" references a missing SOP: {sid}", r.name),
                    )
                    .param("name", r.name.as_str())
                    .param("sopId", sid)
                    .into());
                }
            }
        }
        if let Some(h) = &self.active_hours {
            h.check()?;
        }
        Ok(())
    }

    /// Canonical memory scope key for a workspace: `<host>:<cwd>`
    pub fn workspace_key(host: &str, cwd: &str) -> String {
        if cwd.trim().is_empty() {
            String::new()
        } else {
            format!("{}:{}", host.trim(), cwd.trim())
        }
    }

    /// Find an SOP by exact id
    pub fn sop_by_id(&self, id: &str) -> Option<&Sop> {
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        self.sops.iter().find(|s| s.id == id)
    }

    /// Find an SOP by exact id, or unique case-insensitive name
    pub fn find_sop(&self, query: &str) -> Option<&Sop> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        if let Some(s) = self.sops.iter().find(|s| s.id == q) {
            return Some(s);
        }
        let matches: Vec<&Sop> = self.sops.iter().filter(|s| s.name.eq_ignore_ascii_case(q)).collect();
        (matches.len() == 1).then(|| matches[0])
    }

    /// Find a workspace by index, canonical `<host>:<cwd>`, name, exact path, or unique folder basename
    pub fn find_workspace(&self, v: &serde_json::Value) -> Option<&Workspace> {
        if let Some(i) = v.as_u64() {
            return self.workspaces.get(i as usize);
        }
        let s = v.as_str()?.trim();
        if s.is_empty() {
            return None;
        }
        self.workspaces
            .iter()
            .find(|w| Self::workspace_key(&w.host, &w.cwd) == s)
            .or_else(|| self.workspaces.iter().find(|w| !w.name.is_empty() && w.name.eq_ignore_ascii_case(s)))
            .or_else(|| self.workspaces.iter().find(|w| w.cwd == s))
            .or_else(|| {
                let matches: Vec<&Workspace> = self
                    .workspaces
                    .iter()
                    .filter(|w| w.cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next() == Some(s))
                    .collect();
                (matches.len() == 1).then(|| matches[0])
            })
            .or_else(|| s.parse::<usize>().ok().and_then(|i| self.workspaces.get(i)))
    }

    /// Whether `sender` on `instance` is on the allow list
    pub fn allowed(&self, instance: &str, sender: &str) -> bool {
        self.allow.iter().any(|a| a.instance == instance && a.ids.iter().any(|i| i == sender))
    }

    /// Maintain monotonic per-SOP versions against both the previously saved list and historical peaks.
    /// Guarantees deleted-then-recreated/restored SOP ids advance strictly past any version old tasks saw.
    pub fn bump_sop_versions_with_history(&mut self, prev: &[Sop], history: &mut SopHistory) {
        for s in &mut self.sops {
            let hist_ver = history.max_version.get(&s.id).copied().unwrap_or(0);
            if let Some(old) = prev.iter().find(|p| p.id == s.id) {
                let base = old.version.max(hist_ver).max(1);
                s.version = if s.content_eq(old) { base } else { base.saturating_add(1) };
            } else {
                s.version = if hist_ver > 0 { hist_ver.saturating_add(1) } else { s.version.max(1) };
            }
            history.record_sop_id(&s.id, s.version);
        }
    }

    /// Maintain monotonic per-SOP versions against a previously saved list.
    pub fn bump_sop_versions(&mut self, prev: &[Sop]) {
        let mut history = SopHistory::default();
        self.bump_sop_versions_with_history(prev, &mut history);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_minimal_bot_gets_safe_defaults() {
        let mut c: BotConfig = serde_json::from_value(json!({
            "name": " Issue helper ",
            "bot": {"host": "local", "tool": "claude"}
        }))
        .unwrap();
        c.normalize();
        c.validate().unwrap();
        assert_eq!(c.name, "Issue helper");
        assert!(!c.enabled);
        assert_eq!(c.accept, Accept::Observe);
        assert_eq!(c.ambient, Ambient::Record);
        assert_eq!(c.task.permission_mode, "bypass");
        assert!(!c.task.computer_use);
        assert_eq!(c.notify, ["app"]);
        assert_eq!(c.compact_at, 70);
    }

    #[test]
    fn shell_and_unknown_tools_are_rejected() {
        let mut c: BotConfig = serde_json::from_value(json!({"name": "x", "bot": {"host": "local", "tool": "shell"}})).unwrap();
        assert!(c.validate().is_err());
        c.bot.tool = "codex".into();
        c.task.tool = "files".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn extra_task_tools_drop_duplicates_and_reject_unknown_ones() {
        let mut c: BotConfig = serde_json::from_value(json!({
            "name": "x",
            "bot": {"host": "local", "tool": "claude"},
            "task": {"tool": "codex", "tools": ["claude", "codex", "claude", "kiro"]}
        }))
        .unwrap();
        c.normalize();
        c.validate().unwrap();
        assert_eq!(c.task_tools(), ["codex", "claude", "kiro"]);
        c.task.tools.push("shell".into());
        assert!(c.validate().is_err());
    }

    #[test]
    fn routines_get_unique_ids_and_bad_schedules_are_rejected() {
        let mut c: BotConfig = serde_json::from_value(json!({
            "name": "x",
            "bot": {"host": "local", "tool": "claude"},
            "routines": [
                {"name": "a", "schedule": "0  9 * * 1-5", "prompt": "p"},
                {"id": "r1", "name": "b", "schedule": "*/30 * * * *", "prompt": "p"},
                {"id": "keep", "name": "c", "schedule": "0 18 * * *", "prompt": "p", "enabled": false}
            ]
        }))
        .unwrap();
        c.normalize();
        c.validate().unwrap();
        let ids: Vec<_> = c.routines.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids[0] != ids[1] && ids[2] == "keep");
        assert_eq!(c.routines[0].schedule, "0 9 * * 1-5");
        assert!(c.routines[0].enabled && !c.routines[2].enabled);
        c.routines[1].schedule = "every morning".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn active_hours_can_span_midnight() {
        use chrono::NaiveDate;
        let at = |d: u32, h: u32, m: u32| NaiveDate::from_ymd_opt(2026, 11, d).unwrap().and_hms_opt(h, m, 0).unwrap();
        // 2026-11-09 is a Monday
        let work = ActiveHours { days: vec![1, 2, 3, 4, 5], start: "09:00".into(), end: "18:00".into() };
        work.check().unwrap();
        assert!(work.contains(at(9, 9, 0)));
        assert!(!work.contains(at(9, 18, 0)));
        assert!(!work.contains(at(15, 10, 0)));
        let night = ActiveHours { days: vec![5], start: "22:00".into(), end: "02:00".into() };
        assert!(night.contains(at(13, 23, 0)));
        assert!(night.contains(at(14, 1, 30)));
        assert!(!night.contains(at(13, 1, 30)));
        assert!(ActiveHours { days: vec![], start: "9".into(), end: "18:00".into() }.check().is_err());
    }

    #[test]
    fn find_workspace_matches_by_index_name_path_or_basename() {
        let mut c: BotConfig = serde_json::from_value(json!({
            "name": "x",
            "bot": {"host": "local", "tool": "claude"},
            "workspaces": [
                {"host": "local", "cwd": "/git/yi-console", "name": " console ", "about": " desktop app "},
                {"host": "mac", "cwd": "/Users/me/docs"}
            ]
        }))
        .unwrap();
        c.normalize();
        assert_eq!(c.workspaces[0].name, "console");
        assert_eq!(c.workspaces[0].about, "desktop app");
        assert_eq!(c.find_workspace(&json!(1)).unwrap().cwd, "/Users/me/docs");
        assert_eq!(c.find_workspace(&json!("Console")).unwrap().cwd, "/git/yi-console");
        assert_eq!(c.find_workspace(&json!("/Users/me/docs")).unwrap().host, "mac");
        assert_eq!(c.find_workspace(&json!("yi-console")).unwrap().name, "console");
        assert_eq!(c.find_workspace(&json!("0")).unwrap().name, "console");
        assert_eq!(c.find_workspace(&json!("mac:/Users/me/docs")).unwrap().host, "mac");
        assert!(c.find_workspace(&json!("missing")).is_none());
        assert!(c.find_workspace(&json!("")).is_none());
    }

    #[test]
    fn sops_get_unique_ids_and_validate_routine_links() {
        let mut c: BotConfig = serde_json::from_value(json!({
            "name": "x",
            "bot": {"host": "local", "tool": "claude"},
            "sops": [
                {"name": " Fix Bug ", "when": " bug issue ", "how": " repo then worktree ", "askHuman": " after root cause ", "delivery": " run tests "},
                {"id": "s1", "name": "Daily Check", "when": "09:00", "how": "check CI", "enabled": false}
            ],
            "routines": [
                {"name": "Morning", "schedule": "0 9 * * *", "prompt": "check", "sopId": " s1 "}
            ]
        }))
        .unwrap();
        c.normalize();
        c.validate().unwrap();
        // s1 was claimed by the second SOP; the first gets s2
        assert_eq!(c.sops[0].id, "s2");
        assert_eq!(c.sops[0].name, "Fix Bug");
        assert_eq!(c.sops[1].id, "s1");
        assert!(!c.sops[1].enabled);
        assert_eq!(c.routines[0].sop_id.as_deref(), Some("s1"));
        assert_eq!(c.find_sop("s2").unwrap().name, "Fix Bug");
        assert_eq!(c.find_sop("fix bug").unwrap().id, "s2");
        // Missing SOP id fails validation
        c.routines[0].sop_id = Some("s99".into());
        assert!(c.validate().is_err());
        c.routines[0].sop_id = None;
        c.sops[0].how.clear();
        assert!(c.validate().is_err());
    }

    #[test]
    fn sop_versions_bump_on_content_changes_and_refs_normalize() {
        let mut c: BotConfig = serde_json::from_value(json!({
            "name": "x",
            "bot": {"host": "local", "tool": "claude"},
            "sops": [{
                "id": "s1",
                "name": "Fix Bug",
                "when": "bug",
                "how": "investigate",
                "references": [
                    {"slug": " PR Checklist ", "title": "PR Checks", "when": "before ready", "content": "- run tests"},
                    {"slug": "", "content": "- check rollback"}
                ]
            }]
        }))
        .unwrap();
        c.normalize();
        c.validate().unwrap();
        assert_eq!(c.sops[0].version, 1);
        assert_eq!(c.sops[0].references[0].slug, "pr-checklist");
        assert_eq!(c.sops[0].references[1].slug, "ref-1");

        // Unchanged save preserves version
        let mut c2 = c.clone();
        c2.bump_sop_versions(&c.sops);
        assert_eq!(c2.sops[0].version, 1);

        // Changed content bumps version monotonically
        c2.sops[0].delivery = "include test output".into();
        c2.bump_sop_versions(&c.sops);
        assert_eq!(c2.sops[0].version, 2);

        // Empty ref content is rejected
        c2.sops[0].references[0].content.clear();
        assert!(c2.validate().is_err());
    }

    #[test]
    fn sop_history_prevents_id_reuse_and_preserves_version_watermark() {
        let mut hist = SopHistory::default();
        let mut c1: BotConfig = serde_json::from_value(json!({
            "name": "x",
            "bot": {"host": "local", "tool": "claude"},
            "sops": [{"name": "First", "when": "w1", "how": "h1"}]
        }))
        .unwrap();
        c1.normalize_with_sop_history(&mut hist);
        c1.bump_sop_versions_with_history(&[], &mut hist);
        assert_eq!(c1.sops[0].id, "s1");
        assert_eq!(c1.sops[0].version, 1);

        // Edit s1 -> v2, then delete s1 and add a brand-new SOP without an explicit id
        let mut c2 = c1.clone();
        c2.sops[0].how = "h1 v2".into();
        c2.normalize_with_sop_history(&mut hist);
        c2.bump_sop_versions_with_history(&c1.sops, &mut hist);
        assert_eq!(c2.sops[0].version, 2);

        let mut c3 = c2.clone();
        c3.sops = vec![serde_json::from_value(json!({"name": "Second", "when": "w2", "how": "h2"})).unwrap()];
        c3.normalize_with_sop_history(&mut hist);
        c3.bump_sop_versions_with_history(&c2.sops, &mut hist);
        // Must allocate s2, never reuse deleted s1
        assert_eq!(c3.sops[0].id, "s2");
        assert_eq!(c3.sops[0].version, 1);

        // Restoring an explicit s1 later must bump strictly above historical max_version (2)
        let mut c4 = c3.clone();
        c4.sops.push(c2.sops[0].clone());
        c4.sops[1].version = 1; // caller tried resetting version back to 1
        c4.normalize_with_sop_history(&mut hist);
        c4.bump_sop_versions_with_history(&c3.sops, &mut hist);
        assert_eq!(c4.sops[1].id, "s1");
        assert!(c4.sops[1].version >= 3);
    }
}
