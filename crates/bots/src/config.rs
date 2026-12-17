//! Bot configuration (stored as JSON in `bots.config`), with first-principles L1 rules,
//! action policy matrix, owner identities, routines, SOPs, and validation.

use crate::rules::IngressRule;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use yi_proto::{error_codes, AppError};

/// Validate whether an AI agent identifier is eligible to run a Bot or Bot task.
/// When `allowed` is provided (from `DaemonBackend::mcp_supported_agents`), membership in that
/// runtime list is strictly required so disabled or `passMcpServers: false` custom ACP agents are rejected.
/// When `allowed` is `None` (offline fallback or unchanged persisted field preservation), any
/// syntactically valid `AgentId` is accepted (still rejecting `shell`/`files`/`browser`/bare `"acp"`).
pub fn is_valid_bot_agent_for(id: &str, allowed: Option<&[String]>) -> bool {
    let Ok(aid) = yi_proto::AgentId::try_new(id) else {
        return false;
    };
    if let Some(list) = allowed {
        return list.iter().any(|a| a == aid.as_str());
    }
    true
}

/// Offline fallback validator when no `DaemonBackend` agent capability list is available.
pub fn is_valid_bot_agent(id: &str) -> bool {
    is_valid_bot_agent_for(id, None)
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PolicyDecision {
    /// Execute autonomously without asking the owner.
    Auto,
    /// Pause and create a unified Interaction for the owner to approve/edit/reject.
    #[default]
    Confirm,
    /// Refuse automatically in non-owner turns.
    Deny,
}

impl PolicyDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Confirm => "confirm",
            Self::Deny => "deny",
        }
    }
}

/// Fine-grained autonomy policy matrix: decides what the Bot may do autonomously vs ask first.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActionPolicy {
    /// Replying directly to an owner DM/conversation.
    #[serde(default = "policy_auto")]
    pub reply_owner: PolicyDecision,
    /// Replying in group chats or to external users.
    #[serde(default = "policy_confirm")]
    pub reply_external: PolicyDecision,
    /// Proactive sends/notifications initiated outside a direct reply.
    #[serde(default = "policy_confirm")]
    pub send_external: PolicyDecision,
    /// Spawning read-only (`repo`) or isolated (`scratch`) investigation tasks.
    #[serde(default = "policy_auto")]
    pub spawn_readonly_task: PolicyDecision,
    /// Spawning mutating (`worktree`) code tasks or desktop GUI (`computer_use`) tasks.
    #[serde(default = "policy_confirm")]
    pub spawn_mutate_task: PolicyDecision,
    /// Calling connector tools marked `risk: "read"`.
    #[serde(default = "policy_auto")]
    pub tool_read: PolicyDecision,
    /// Calling connector tools marked `risk: "write"`.
    #[serde(default = "policy_confirm")]
    pub tool_write: PolicyDecision,
    /// Calling connector tools marked `risk: "destructive"`.
    #[serde(default = "policy_confirm")]
    pub tool_destructive: PolicyDecision,
    /// Per-tool overrides keyed by `"server:tool"` (preferred) or `"tool"`.
    /// Takes precedence over the category defaults (`tool_read` / `tool_write` / `tool_destructive`).
    #[serde(default)]
    pub tool_overrides: BTreeMap<String, PolicyDecision>,
}

impl ActionPolicy {
    /// Resolve the effective base policy for an external MCP tool, checking explicit per-tool overrides first.
    /// Returns `(policy_slot_key, base_decision, allow_rule_override)`.
    pub fn resolve_tool(&self, server: &str, tool: &str, risk: &str) -> (String, PolicyDecision, bool) {
        let scoped = if server.is_empty() {
            tool.to_string()
        } else {
            format!("{server}:{tool}")
        };
        if let Some(&dec) = self.tool_overrides.get(&scoped) {
            return (format!("tool:{scoped}"), dec, false);
        }
        if let Some(&dec) = self.tool_overrides.get(tool) {
            return (format!("tool:{scoped}"), dec, false);
        }
        match risk {
            "read" => ("toolRead".into(), self.tool_read, true),
            "destructive" => ("toolDestructive".into(), self.tool_destructive, false),
            _ => ("toolWrite".into(), self.tool_write, true),
        }
    }
}

fn policy_auto() -> PolicyDecision {
    PolicyDecision::Auto
}
fn policy_confirm() -> PolicyDecision {
    PolicyDecision::Confirm
}

impl Default for ActionPolicy {
    fn default() -> Self {
        Self {
            reply_owner: PolicyDecision::Auto,
            reply_external: PolicyDecision::Confirm,
            send_external: PolicyDecision::Confirm,
            spawn_readonly_task: PolicyDecision::Auto,
            spawn_mutate_task: PolicyDecision::Confirm,
            tool_read: PolicyDecision::Auto,
            tool_write: PolicyDecision::Confirm,
            tool_destructive: PolicyDecision::Confirm,
            tool_overrides: BTreeMap::new(),
        }
    }
}

/// Authorized owner identities on an external connector (used to verify who may approve
/// interactions from external apps like Feishu and recognize owner DMs).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OwnerIdentity {
    /// Connector id (external connector id or built-in instance id).
    pub connector_id: String,
    /// Platform-native user ids (e.g. Feishu `ou_...`, email address, Slack user id).
    #[serde(default)]
    pub ids: Vec<String>,
}

/// Background overnight tool-free Memory Tidy-Up settings (enabled by default).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotTidyUpConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// `"night"` (daily 03:00–08:00 when idle & dirty) or `"week"` (weekly).
    #[serde(default = "default_tidy_schedule")]
    pub schedule: String,
}

fn default_tidy_schedule() -> String {
    "night".into()
}

impl Default for BotTidyUpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            schedule: default_tidy_schedule(),
        }
    }
}

/// Hard read-only proactive inspection (Look Around) settings (disabled by default; opt-in per Bot).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotLookAroundConfig {
    #[serde(default)]
    pub enabled: bool,
    /// `"weekdays-4h"` | `"weekdays-2h"` | `"mornings"` | `"daily"`
    #[serde(default = "default_look_around_schedule")]
    pub schedule: String,
    #[serde(default)]
    pub focus: String,
}

fn default_look_around_schedule() -> String {
    "weekdays-4h".into()
}

impl Default for BotLookAroundConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: default_look_around_schedule(),
            focus: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BotConfig {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// Built-in preset avatar identifier (e.g. `"panda"`, `"red-panda"`). Absent falls back to a deterministic default in UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    /// When true, external events are evaluated and the Bot records what it would do without
    /// carrying out external replies, mutating tools, or external-triggered tasks.
    #[serde(default)]
    pub dry_run: bool,
    /// Optional workspaces (directories on this host) tasks may operate in.
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    /// The Bot's own persistent session.
    pub bot: SessionSpec,
    #[serde(default)]
    pub task: TaskDefaults,
    /// Built-in instance ids or external connector ids whose events this Bot receives.
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Where notifications and interactive confirmation cards go: `"app"` plus connector ids.
    #[serde(default = "default_notify")]
    pub notify: Vec<String>,
    /// Ordered L1 deterministic ingress rules evaluated before waking the LLM.
    #[serde(default)]
    pub rules: Vec<IngressRule>,
    /// Default action autonomy matrix (auto / confirm / deny).
    #[serde(default)]
    pub policy: ActionPolicy,
    /// Authorized owner identities per connector (for external interaction approval & owner DM recognition).
    #[serde(default)]
    pub owners: Vec<OwnerIdentity>,
    #[serde(default)]
    pub budget: Budget,
    /// Scheduled instructions the Bot runs on its own.
    #[serde(default)]
    pub routines: Vec<Routine>,
    /// External connector events outside these hours wait until they start; None = always.
    #[serde(default)]
    pub active_hours: Option<ActiveHours>,
    /// User layer of the prompt.
    #[serde(default)]
    pub prompt: PromptSections,
    /// Structured per-scenario operating procedures (injected on demand per task).
    #[serde(default)]
    pub sops: Vec<Sop>,
    #[serde(default)]
    pub prompt_revision: u32,
    /// Compact the Bot session when its context use passes this percentage.
    #[serde(default = "default_compact_at")]
    pub compact_at: u32,
    /// Overnight tool-free Memory Tidy-Up (enabled by default).
    #[serde(default)]
    pub tidy_up: BotTidyUpConfig,
    /// Proactive hard read-only Look Around inspection (disabled by default).
    #[serde(default)]
    pub look_around: BotLookAroundConfig,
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
    /// Defaults to `"local"` on daemon-hosted Bots.
    #[serde(default = "default_local_host")]
    pub host: String,
    pub cwd: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub about: String,
}

fn default_local_host() -> String {
    "local".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSpec {
    #[serde(default = "default_local_host")]
    pub host: String,
    /// Empty: `~/.yi-console/bots/<bot id>`
    #[serde(default)]
    pub cwd: String,
    #[serde(alias = "agent")]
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
    #[serde(default = "default_task_tool", alias = "agent")]
    pub tool: String,
    #[serde(default, alias = "agents")]
    pub tools: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default = "default_task_mode")]
    pub permission_mode: String,
    /// Allow tasks to operate the host's desktop GUI when `spawn_task` passes `computer_use: true`.
    #[serde(default)]
    pub computer_use: bool,
    /// Allow tasks to use the built-in AI browser (`yi_browser`) when `spawn_task` passes `browser_use: true`.
    #[serde(default = "yes")]
    pub browser_use: bool,
    #[serde(default = "default_max")]
    pub max_concurrent: u32,
    /// 0: no limit
    #[serde(default = "default_timeout")]
    pub timeout_minutes: u32,
    /// Days an ended task keeps its session; 0: forever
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
        Self {
            tool: default_task_tool(),
            tools: vec![],
            model: None,
            effort: None,
            account_id: None,
            permission_mode: default_task_mode(),
            computer_use: false,
            browser_use: true,
            max_concurrent: default_max(),
            timeout_minutes: default_timeout(),
            keep_days: default_keep_days(),
        }
    }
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

/// Persistent per-Bot SOP id & version watermark (`kv`: `bot:<id>` / `sop_history`).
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Sop {
    #[serde(default)]
    pub id: String,
    #[serde(default = "one")]
    pub version: u32,
    pub name: String,
    pub when: String,
    pub how: String,
    #[serde(default)]
    pub ask_human: String,
    #[serde(default)]
    pub delivery: String,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActiveHours {
    /// ISO weekdays, 1 = Monday; empty = every day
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
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub communication: String,
    #[serde(default)]
    pub delivery: String,
}

impl BotConfig {
    pub fn normalize_with_sop_history(&mut self, history: &mut SopHistory) {
        self.id = self.id.trim().to_string();
        self.name = self.name.trim().to_string();
        self.avatar = self
            .avatar
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if self.bot.host.trim().is_empty() {
            self.bot.host = "local".into();
        }
        if self.notify.is_empty() {
            self.notify = default_notify();
        }
        self.compact_at = self.compact_at.clamp(30, 95);
        self.task.max_concurrent = self.task.max_concurrent.clamp(1, 20);
        for w in &mut self.workspaces {
            if w.host.trim().is_empty() {
                w.host = "local".into();
            }
            w.cwd = w.cwd.trim().to_string();
            w.name = w.name.trim().to_string();
            w.about = w.about.trim().to_string();
        }
        self.bot.cwd = self.bot.cwd.trim().to_string();
        self.bot.tool = self.bot.tool.trim().to_string();
        self.task.tool = self.task.tool.trim().to_string();
        self.task.tools = self
            .task
            .tools
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        // Normalize rules
        let mut used_rules = std::collections::HashSet::new();
        for rule in &mut self.rules {
            rule.normalize();
            if !rule.id.is_empty() && !used_rules.insert(rule.id.clone()) {
                rule.id.clear();
            }
        }
        for rule in &mut self.rules {
            if rule.id.is_empty() {
                rule.id = (1..).map(|n| format!("rule_{n}")).find(|i| !used_rules.contains(i)).unwrap();
                used_rules.insert(rule.id.clone());
            }
        }
        // Normalize owners
        for o in &mut self.owners {
            o.connector_id = o.connector_id.trim().to_string();
            o.ids = o
                .ids
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        self.owners.retain(|o| !o.connector_id.is_empty() && !o.ids.is_empty());

        // Normalize routines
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

        // Normalize SOPs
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
        self.task.tools.retain(|t| {
            !seen.contains(t) && {
                seen.push(t.clone());
                true
            }
        });
    }

    pub fn normalize(&mut self) {
        let mut history = SopHistory::default();
        self.normalize_with_sop_history(&mut history);
    }

    pub fn task_tools(&self) -> Vec<&str> {
        std::iter::once(self.task.tool.as_str())
            .chain(self.task.tools.iter().map(String::as_str))
            .collect()
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_with_allowed(None)
    }

    pub fn validate_with_allowed(&self, allowed: Option<&[String]>) -> Result<()> {
        self.validate_with_allowed_diff(None, allowed)
    }

    /// Validate Bot configuration syntax unconditionally, while enforcing dynamic host MCP
    /// capability checks (`allowed`) only for newly created Bots, re-enabled Bots, or newly
    /// changed/added agent selections (so disabling or updating metadata on a Bot whose custom
    /// ACP agent was later disabled/removed is never blocked).
    pub fn validate_with_allowed_diff(
        &self,
        old: Option<&BotConfig>,
        allowed: Option<&[String]>,
    ) -> Result<()> {
        if self.name.is_empty() || self.name.chars().count() > 40 {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.nameInvalid",
                "Bot name is required and must be at most 40 characters",
            )
            .into());
        }
        if let Some(av) = self.avatar.as_deref() {
            let valid = !av.is_empty()
                && av.len() <= 32
                && av
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && av
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
            if !valid {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.avatarInvalid",
                    "Invalid Bot avatar identifier",
                )
                .param("avatar", av)
                .into());
            }
        }
        let enforce_all = match old {
            None => true,
            Some(prev) => self.enabled && !prev.enabled,
        };
        let bot_changed = old.is_none_or(|p| p.bot.tool.trim() != self.bot.tool.trim());
        let bot_ok = if enforce_all || bot_changed {
            is_valid_bot_agent_for(&self.bot.tool, allowed)
        } else {
            is_valid_bot_agent_for(&self.bot.tool, allowed) || is_valid_bot_agent(&self.bot.tool)
        };
        if !bot_ok {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.toolUnsupported",
                format!("Bots can only use AI agents that support MCP: {}", self.bot.tool),
            )
            .param("tool", self.bot.tool.as_str())
            .param("agent", self.bot.tool.as_str())
            .into());
        }
        let task_changed = old.is_none_or(|p| p.task.tool.trim() != self.task.tool.trim());
        let task_ok = if enforce_all || task_changed {
            is_valid_bot_agent_for(&self.task.tool, allowed)
        } else {
            is_valid_bot_agent_for(&self.task.tool, allowed) || is_valid_bot_agent(&self.task.tool)
        };
        if !task_ok {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.taskToolUnsupported",
                format!("Tasks can only use AI agents that support MCP: {}", self.task.tool),
            )
            .param("tool", self.task.tool.as_str())
            .param("agent", self.task.tool.as_str())
            .into());
        }
        for t in &self.task.tools {
            let item_changed = old.is_none_or(|p| !p.task.tools.iter().any(|x| x.trim() == t.trim()));
            let item_ok = if enforce_all || item_changed {
                is_valid_bot_agent_for(t, allowed)
            } else {
                is_valid_bot_agent_for(t, allowed) || is_valid_bot_agent(t)
            };
            if !item_ok {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.taskToolUnsupported",
                    format!("Tasks can only use AI agents that support MCP: {t}"),
                )
                .param("tool", t.as_str())
                .param("agent", t.as_str())
                .into());
            }
        }
        for w in &self.workspaces {
            if w.cwd.is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.workspaceIncomplete",
                    "Each workspace requires a directory",
                )
                .into());
            }
        }
        for rule in &self.rules {
            rule.validate()?;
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
            if let Err(e) = crate::builtin::cron::Cron::parse(&r.schedule) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.routineScheduleInvalid",
                    format!("Routine \"{}\" has an invalid schedule: {e:#}", r.name),
                )
                .param("name", r.name.as_str())
                .param("cause", format!("{e:#}"))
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

    pub fn workspace_key(host: &str, cwd: &str) -> String {
        if cwd.trim().is_empty() {
            String::new()
        } else {
            let h = if host.trim().is_empty() { "local" } else { host.trim() };
            format!("{h}:{}", cwd.trim())
        }
    }

    pub fn sop_by_id(&self, id: &str) -> Option<&Sop> {
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        self.sops.iter().find(|s| s.id == id)
    }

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

    /// True if `sender_id` is configured as an authorized Owner on `connector_id` (or wildcard `"*"`).
    pub fn is_owner_sender(&self, connector_id: &str, sender_id: &str) -> bool {
        if sender_id.trim().is_empty() {
            return false;
        }
        self.owners.iter().any(|o| {
            (o.connector_id == connector_id || o.connector_id == "*")
                && o.ids.iter().any(|id| id == sender_id || id == "*")
        })
    }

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

    pub fn bump_sop_versions(&mut self, prev: &[Sop]) {
        let mut history = SopHistory::default();
        self.bump_sop_versions_with_history(prev, &mut history);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_runtime_allowed_list_rejects_all_agents_without_offline_fallback() {
        let empty: Vec<String> = Vec::new();
        assert!(!is_valid_bot_agent_for("claude", Some(&empty)));
        assert!(!is_valid_bot_agent_for("acp:foo", Some(&empty)));

        let subset = vec!["codex".to_string(), "acp:ok".to_string()];
        assert!(is_valid_bot_agent_for("codex", Some(&subset)));
        assert!(is_valid_bot_agent_for("acp:ok", Some(&subset)));
        assert!(!is_valid_bot_agent_for("claude", Some(&subset)));
        assert!(!is_valid_bot_agent_for("acp:disabled", Some(&subset)));

        // Offline fallback (allowed == None) remains available when host metadata is absent.
        assert!(is_valid_bot_agent_for("claude", None));
        assert!(is_valid_bot_agent_for("acp:foo", None));
        assert!(!is_valid_bot_agent_for("shell", None));
    }

    #[test]
    fn avatar_normalizes_and_validates_strict_slugs() {
        let mut cfg: BotConfig = serde_json::from_value(serde_json::json!({
            "name": "Helper",
            "avatar": "  panda  ",
            "bot": { "tool": "claude" }
        }))
        .unwrap();
        cfg.normalize();
        assert_eq!(cfg.avatar.as_deref(), Some("panda"));
        assert!(cfg.validate().is_ok());

        // Blank avatar normalizes cleanly to None
        cfg.avatar = Some("   ".into());
        cfg.normalize();
        assert_eq!(cfg.avatar, None);
        assert!(cfg.validate().is_ok());

        // Reject uppercase, path traversal, data URLs, and oversized slugs
        for bad in ["Bot-Amber", "../evil", "data:image/png;base64,abc", "has space", "-leading", &"a".repeat(33)] {
            cfg.avatar = Some(bad.into());
            assert!(cfg.validate().is_err(), "expected invalid avatar `{bad}` to be rejected");
        }
    }
}
