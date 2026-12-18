//! Open AI Agent domain types, capability descriptors, auth UI schemas, and v1/v2 wire compatibility helpers.

use crate::{AccountIsolation, ToolKind, ToolNativeStatus, ToolOverride};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::fmt;

/// Reserved non-AI session kind slugs that must never be constructed as an `AgentId`.
pub const NON_AI_SESSION_SLUGS: [&str; 3] = ["shell", "files", "browser"];

/// Prefix for user-configured custom ACP agent identifiers (`"acp:<slug>"`).
pub const CUSTOM_ACP_PREFIX: &str = "acp:";

/// Validates a lowercase agent slug (`[a-z0-9_-]{1,64}`), matching `acp_agents::valid_id`.
pub fn is_valid_agent_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Open, validated AI Agent identifier.
///
/// Valid forms:
/// - Built-in or future agent slug: `[a-z0-9_-]{1,64}`, excluding `"acp"`, `"shell"`, `"files"`, `"browser"`.
/// - User-configured custom ACP agent: `"acp:<slug>"`, where `<slug>` satisfies `[a-z0-9_-]{1,64}`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AgentId(String);

impl AgentId {
    /// Validate and construct an `AgentId`.
    pub fn try_new(raw: impl AsRef<str>) -> Result<Self, &'static str> {
        let s = raw.as_ref().trim();
        if s.is_empty() || s == "acp" || NON_AI_SESSION_SLUGS.contains(&s) {
            return Err("invalid agent id");
        }
        if let Some(slug) = s.strip_prefix(CUSTOM_ACP_PREFIX) {
            if !is_valid_agent_slug(slug) {
                return Err("invalid custom ACP agent slug");
            }
            return Ok(Self(s.to_string()));
        }
        if !is_valid_agent_slug(s) {
            return Err("invalid agent slug");
        }
        Ok(Self(s.to_string()))
    }

    /// Construct a validated custom ACP agent ID (`"acp:<slug>"`).
    pub fn custom_acp(slug: &str) -> Result<Self, &'static str> {
        let slug = slug.trim();
        if !is_valid_agent_slug(slug) {
            return Err("invalid custom ACP agent slug");
        }
        Ok(Self(format!("{CUSTOM_ACP_PREFIX}{slug}")))
    }

    /// Construct from a known-valid static built-in slug.
    pub fn builtin(slug: &'static str) -> Self {
        Self::try_new(slug).expect("built-in agent slug must be valid")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn custom_acp_slug(&self) -> Option<&str> {
        self.0.strip_prefix(CUSTOM_ACP_PREFIX)
    }

    pub fn is_custom_acp(&self) -> bool {
        self.custom_acp_slug().is_some()
    }

    /// Convert to legacy `(tool, acp_agent_id)` string pair for wire JSON and SQLite persistence.
    ///
    /// Contract:
    /// - Known v1 built-in agents emit `(slug, None)`.
    /// - Custom ACP agents emit `("acp", Some(slug))`.
    /// - Newer open built-in agents not present in the frozen v1 `ToolKind` enum emit `(slug, None)`
    ///   so v2.0+ daemons/clients and untyped v1 TypeScript UIs preserve the readable agent ID
    ///   without corrupting it into bare `"acp"` (on rollback to a pre-v2 daemon, `store.rs` skips
    ///   rows whose `"tool"` is absent from the old enum; legacy typed Rust v1 clients without
    ///   `normalize_open_agent_object` do not support mixing newer open built-in agent sessions).
    pub fn to_legacy_pair(&self) -> (&str, Option<&str>) {
        match self.custom_acp_slug() {
            Some(slug) => ("acp", Some(slug)),
            None => (self.as_str(), None),
        }
    }

    /// Parse from a legacy `(tool, acp_agent_id)` pair.
    pub fn from_legacy_pair(tool: &str, acp_agent_id: Option<&str>) -> Result<Self, &'static str> {
        let t = tool.trim();
        if t == "acp" {
            let slug = acp_agent_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("missing acpAgentId for legacy tool 'acp'")?;
            Self::custom_acp(slug)
        } else {
            Self::try_new(t)
        }
    }

    /// Convert from legacy `ToolKind` + optional `acp_agent_id`.
    /// Returns `None` for non-AI kinds (`Shell`, `Files`, `Browser`) or `ToolKind::Acp` without a valid slug.
    pub fn from_tool_kind(kind: ToolKind, acp_agent_id: Option<&str>) -> Option<Self> {
        match kind {
            ToolKind::Shell | ToolKind::Files | ToolKind::Browser => None,
            ToolKind::Acp => acp_agent_id.and_then(|slug| Self::custom_acp(slug).ok()),
            other => Self::try_new(other.as_str()).ok(),
        }
    }

    /// Map back to legacy `ToolKind` if this agent corresponds to a legacy built-in or custom ACP slot.
    pub fn to_tool_kind(&self) -> Option<ToolKind> {
        if self.is_custom_acp() {
            Some(ToolKind::Acp)
        } else {
            ToolKind::parse(self.as_str()).filter(|k| !matches!(k, ToolKind::Acp | ToolKind::Shell | ToolKind::Files | ToolKind::Browser))
        }
    }

    /// Populate the in-memory legacy `tool: ToolKind` shadow field on `impl_agent_wire_compat!`
    /// structs, falling back to `ToolKind::Acp` for open built-in agents not present in the frozen
    /// v1 enum. On serialization, `overlay_open_agent_wire` always replaces wire JSON `"tool"` with
    /// `to_legacy_pair().0`.
    pub fn legacy_tool_fallback(&self) -> ToolKind {
        self.to_tool_kind().unwrap_or(ToolKind::Acp)
    }

    /// Map to legacy `(ToolKind, Option<acp_agent_id>)` when representable in v1.
    pub fn to_tool_pair(&self) -> Option<(ToolKind, Option<String>)> {
        let kind = self.to_tool_kind()?;
        let slug = self.custom_acp_slug().map(str::to_string);
        Some((kind, slug))
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for AgentId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<AgentId> for String {
    fn from(id: AgentId) -> Self {
        id.0
    }
}

impl TryFrom<String> for AgentId {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<&str> for AgentId {
    type Error = &'static str;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl<'de> Deserialize<'de> for AgentId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::try_new(s).map_err(serde::de::Error::custom)
    }
}

/// What a Yi Console session runs: either an AI Agent or a non-AI workspace utility.
/// Serializes as a flat string (`"<agent>"`, `"acp:<slug>"`, `"shell"`, `"files"`, `"browser"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SessionKind {
    Agent(AgentId),
    Shell,
    Files,
    Browser,
}

impl SessionKind {
    /// Parse a flat string (v2 `"acp:copilot"` or v1 `"acp"` + `legacy_acp_agent_id`).
    pub fn parse(raw: &str, legacy_acp_agent_id: Option<&str>) -> Result<Self, &'static str> {
        match raw.trim() {
            "shell" => Ok(SessionKind::Shell),
            "files" => Ok(SessionKind::Files),
            "browser" => Ok(SessionKind::Browser),
            other => Ok(SessionKind::Agent(AgentId::from_legacy_pair(
                other,
                legacy_acp_agent_id,
            )?)),
        }
    }

    /// Convert from legacy `ToolKind` + optional `acp_agent_id`.
    pub fn from_tool_kind(kind: ToolKind, acp_agent_id: Option<&str>) -> Result<Self, &'static str> {
        match kind {
            ToolKind::Shell => Ok(SessionKind::Shell),
            ToolKind::Files => Ok(SessionKind::Files),
            ToolKind::Browser => Ok(SessionKind::Browser),
            other => Ok(SessionKind::Agent(AgentId::from_legacy_pair(
                other.as_str(),
                acp_agent_id,
            )?)),
        }
    }

    pub fn agent_id(&self) -> Option<&AgentId> {
        match self {
            SessionKind::Agent(id) => Some(id),
            _ => None,
        }
    }

    pub fn is_agent(&self) -> bool {
        matches!(self, SessionKind::Agent(_))
    }

    /// Sessions that can spawn a process (AI agents and `Shell`; `Files` and `Browser` have no CLI process).
    pub fn has_process(&self) -> bool {
        !matches!(self, SessionKind::Files | SessionKind::Browser)
    }

    pub fn as_str(&self) -> &str {
        match self {
            SessionKind::Agent(id) => id.as_str(),
            SessionKind::Shell => "shell",
            SessionKind::Files => "files",
            SessionKind::Browser => "browser",
        }
    }

    /// Convert to legacy `(tool, acp_agent_id)` pair for v1 protocol and SQLite rollback compatibility.
    pub fn to_legacy_pair(&self) -> (&str, Option<&str>) {
        match self {
            SessionKind::Agent(id) => id.to_legacy_pair(),
            SessionKind::Shell => ("shell", None),
            SessionKind::Files => ("files", None),
            SessionKind::Browser => ("browser", None),
        }
    }

    /// Map back to legacy `ToolKind` when representable in v1.
    pub fn to_legacy_tool_kind(&self) -> Option<ToolKind> {
        match self {
            SessionKind::Agent(id) => id.to_tool_kind(),
            SessionKind::Shell => Some(ToolKind::Shell),
            SessionKind::Files => Some(ToolKind::Files),
            SessionKind::Browser => Some(ToolKind::Browser),
        }
    }

    /// Map back to legacy `(ToolKind, Option<acp_agent_id>)` when representable in v1.
    pub fn to_tool_pair(&self) -> Option<(ToolKind, Option<String>)> {
        match self {
            SessionKind::Agent(id) => id.to_tool_pair(),
            SessionKind::Shell => Some((ToolKind::Shell, None)),
            SessionKind::Files => Some((ToolKind::Files, None)),
            SessionKind::Browser => Some((ToolKind::Browser, None)),
        }
    }
}

impl fmt::Display for SessionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for SessionKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SessionKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s, None).map_err(serde::de::Error::custom)
    }
}

// ---------- Declarative AI Agent Capability Descriptors ----------

fn default_true() -> bool {
    true
}

/// Supported permission modes per session mode (`structured` vs `terminal`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionModesSpec {
    #[serde(default)]
    pub structured: Vec<String>,
    #[serde(default)]
    pub terminal: Vec<String>,
}

/// When switching into or out of `bypass` permission mode requires restarting the agent process.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum BypassRestartPolicy {
    #[default]
    Never,
    /// Restart only when entering `bypass` from a non-bypass launch.
    OnEnter,
    /// Restart whenever toggling into or out of `bypass` (including custom ACP with bypass overrides).
    OnToggle,
}

/// Declarative mid-turn steering capabilities.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SteerCapability {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub allow_while_waiting_perm: bool,
    #[serde(default)]
    pub allow_slash: bool,
    #[serde(default)]
    pub allow_images: bool,
}

/// Account/credential management model for an AI Agent.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentAuthMode {
    #[default]
    None,
    /// Single-agent multi-account OAuth / API-key profiles (`agents.accounts.*`).
    Accounts,
    /// Multi-provider credential store (`agents.accounts.providers.*`).
    ProviderAuth,
}

/// Declarative history browsing/import capabilities.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCapability {
    #[serde(default)]
    pub supported: bool,
    /// Can scan/list local history metadata from disk without the CLI installed.
    #[serde(default)]
    pub local_listable: bool,
    /// Can read full conversation transcripts directly from local disk (used for offline preview & terminal handoff).
    #[serde(default)]
    pub local_readable: bool,
}

/// Declarative `/compact` UI rendering hints.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompactCapability {
    /// Hide the raw `/compact` user message bubble when the agent emits structured `EventBody::Compact`.
    #[serde(default)]
    pub hide_user_bubble: bool,
    /// Allow compacting indicator to remain active while session status transitions to `idle`.
    #[serde(default)]
    pub allow_idle_active: bool,
}

/// Declarative slash-command and skill invocation behavior.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommandCapability {
    /// Whether `/<skill>` must stay at character 0 (deferring pending handoff / Bot sync blocks).
    #[serde(default = "default_true")]
    pub skill_at_zero: bool,
    /// Whether the agent exposes a built-in `/review` command shortcut in the composer.
    #[serde(default)]
    pub supports_builtin_review: bool,
}

/// Declarative CLI self-upgrade metadata (eliminates a separate single-method `AgentUpdater` sub-trait).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCapability {
    #[serde(default)]
    pub can_update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npm_package: Option<String>,
}

/// Per-turn session usage reporting style for an AI Agent.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SessionUsageMode {
    /// Per-turn token breakdown (default).
    #[default]
    Tokens,
    /// Billed in credits without per-turn token breakdown.
    Credits,
    /// Agent does not report per-turn token or credit usage.
    None,
}

/// Full declarative capability matrix advertised by the daemon for each AI Agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    #[serde(default)]
    pub structured: bool,
    #[serde(default)]
    pub terminal: bool,
    #[serde(default)]
    pub permission_modes: PermissionModesSpec,
    #[serde(default)]
    pub bypass_restart: BypassRestartPolicy,
    #[serde(default)]
    pub mid_turn_steer: SteerCapability,
    #[serde(default)]
    pub effort: bool,
    /// Supports dynamic per-model select options (e.g. Fast / Reasoning toggles).
    #[serde(default)]
    pub model_config: bool,
    /// Supports native session fork for side chats.
    #[serde(default)]
    pub native_fork: bool,
    /// Supports host MCP server injection.
    #[serde(default)]
    pub mcp: bool,
    #[serde(default)]
    pub auth_mode: AgentAuthMode,
    /// For `ProviderAuth` agents: whether a single provider supports multiple stored credentials.
    #[serde(default)]
    pub provider_multi_credential: bool,
    #[serde(default)]
    pub quota: bool,
    #[serde(default)]
    pub session_usage_mode: SessionUsageMode,
    #[serde(default)]
    pub history: HistoryCapability,
    #[serde(default)]
    pub compact: CompactCapability,
    #[serde(default)]
    pub slash_commands: SlashCommandCapability,
    #[serde(default)]
    pub update: UpdateCapability,
    /// Template for "Continue in terminal" copy command, e.g. `"<cli> --resume {id}"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_cli_template: Option<String>,
    /// Optional i18n key / hint describing the native log format for cross-agent handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_format_hint_key: Option<String>,
    /// Supports `session.taskEvents` disk/subagent log replay.
    #[serde(default)]
    pub subagent_log_replay: bool,
    /// Supports agent-native status line script lookup from the agent's local settings file.
    #[serde(default)]
    pub native_statusline: bool,
}

/// Unified detected AI Agent descriptor (both built-in agents and user-configured custom ACP agents).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub id: AgentId,
    pub display_name: String,
    #[serde(default)]
    pub custom: bool,
    #[serde(default = "default_true")]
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
    #[serde(default)]
    pub oauth_isolation: AccountIsolation,
    #[serde(default)]
    pub account_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_label: Option<String>,
    #[serde(default)]
    pub capabilities: AgentCapabilities,
}

// ---------- Declarative Account Auth UI Schema ----------

/// Layout kind for an in-app sign-in flow dialog.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum LoginDialogKind {
    Device,
    Link,
    #[default]
    Paste,
    Terminal,
}

/// One selectable login flow offered by an agent in the "Add account" chooser.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentLoginFlowSpec {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default)]
    pub dialog_kind: LoginDialogKind,
    pub title_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_key: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    /// Only offer this flow on the local host (e.g. localhost OAuth callback server).
    #[serde(default)]
    pub local_only: bool,
    /// For `LoginDialogKind::Terminal`: CLI command to run before capturing login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_step_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_note_key: Option<String>,
}

/// Declarative descriptor for a single field in an agent's API Key profile form.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyFieldSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub advanced: bool,
}

/// Declarative API Key form specification (replaces frontend hardcoded `API_SPEC`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyFormSpec {
    pub key: ApiKeyFieldSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<ApiKeyFieldSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ApiKeyFieldSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<ApiKeyFieldSpec>,
    #[serde(default)]
    pub supports_provider: bool,
    #[serde(default)]
    pub key_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_title_key: Option<String>,
    /// Optional i18n key (`accounts` namespace) for the "Add account" option title;
    /// when omitted, UI falls back to `key.label` or generic `optApiKey`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_title_key: Option<String>,
    /// Optional i18n key (`accounts` namespace) for the "Add account" option subtitle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_subtitle_key: Option<String>,
}

/// Declarative auth & account-manager UI schema returned on `AgentAccountsSummary`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentAuthSchema {
    #[serde(default)]
    pub oauth_label_key: String,
    #[serde(default)]
    pub api_key_label_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_chip_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_flows: Vec<AgentLoginFlowSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relogin_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_form: Option<ApiKeyFormSpec>,
    #[serde(default)]
    pub supports_convert: bool,
    #[serde(default)]
    pub supports_endpoint_test: bool,
}

/// Canonical v2 type aliases over legacy structs while keeping full source compatibility.
pub type AgentOverride = ToolOverride;
pub type AgentNativeStatus = ToolNativeStatus;
pub type AgentAccountsSummary = crate::ToolAccountsSummary;

// ---------- Handoff Event Payload (v1/v2 + SQLite rollback dual-read/dual-write) ----------

/// Payload for `EventBody::Handoff`, preserving v1/v2 wire & SQLite rollback compatibility
/// including legacy persisted custom-ACP handoffs that recorded bare `"tool": "acp"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffPayload {
    pub session_id: String,
    /// Canonical v2 agent id when known (`None` only for legacy persisted bare `"tool": "acp"` rows).
    pub agent: Option<AgentId>,
    /// Legacy `ToolKind` mirror kept in sync for v1 clients and daemon rollback safety.
    pub tool: ToolKind,
    /// Legacy custom ACP slug mirror when `tool == ToolKind::Acp`.
    pub acp_agent_id: Option<String>,
    pub to: bool,
}

impl HandoffPayload {
    /// Construct from a canonical `AgentId`.
    pub fn from_agent(session_id: impl Into<String>, agent: AgentId, to: bool) -> Self {
        let tool = agent.to_tool_kind().unwrap_or(ToolKind::Acp);
        let acp_agent_id = agent.custom_acp_slug().map(str::to_string);
        Self {
            session_id: session_id.into(),
            agent: Some(agent),
            tool,
            acp_agent_id,
            to,
        }
    }

    /// Construct from legacy `(ToolKind, Option<&str>)`.
    pub fn from_legacy(
        session_id: impl Into<String>,
        tool: ToolKind,
        acp_agent_id: Option<&str>,
        to: bool,
    ) -> Self {
        let agent = AgentId::from_tool_kind(tool, acp_agent_id);
        let acp_slug = agent
            .as_ref()
            .and_then(|a| a.custom_acp_slug().map(str::to_string))
            .or_else(|| acp_agent_id.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
        Self {
            session_id: session_id.into(),
            agent,
            tool,
            acp_agent_id: acp_slug,
            to,
        }
    }

    /// Best-effort display string (`"<agent>"`, `"acp:<slug>"`, or legacy `"acp"`).
    pub fn agent_str(&self) -> &str {
        self.agent
            .as_ref()
            .map(AgentId::as_str)
            .unwrap_or_else(|| self.tool.as_str())
    }
}

impl Serialize for HandoffPayload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire<'a> {
            session_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            agent: Option<&'a str>,
            tool: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            acp_agent_id: Option<&'a str>,
            to: bool,
        }
        let derived_agent = if self.agent.is_none() {
            AgentId::from_tool_kind(self.tool, self.acp_agent_id.as_deref())
        } else {
            None
        };
        let effective_agent = self.agent.as_ref().or(derived_agent.as_ref());
        let (legacy_tool, legacy_acp_id) = match effective_agent {
            Some(a) => a.to_legacy_pair(),
            None => (self.tool.as_str(), self.acp_agent_id.as_deref()),
        };
        Wire {
            session_id: &self.session_id,
            agent: effective_agent.map(AgentId::as_str),
            tool: legacy_tool,
            acp_agent_id: legacy_acp_id,
            to: self.to,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for HandoffPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            session_id: String,
            #[serde(default)]
            agent: Option<String>,
            #[serde(default)]
            tool: Option<String>,
            #[serde(default)]
            acp_agent_id: Option<String>,
            to: bool,
        }
        let raw = Raw::deserialize(deserializer)?;
        let acp_hint = raw.acp_agent_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(agent_raw) = raw.agent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            match AgentId::from_legacy_pair(agent_raw, acp_hint) {
                Ok(agent) => return Ok(Self::from_agent(raw.session_id, agent, raw.to)),
                Err(err) => {
                    if let Some(tk) = ToolKind::parse(agent_raw) {
                        return Ok(Self::from_legacy(raw.session_id, tk, acp_hint, raw.to));
                    }
                    return Err(serde::de::Error::custom(err));
                }
            }
        }
        if let Some(tool_raw) = raw.tool.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(agent) = AgentId::from_legacy_pair(tool_raw, acp_hint) {
                return Ok(Self::from_agent(raw.session_id, agent, raw.to));
            }
            if let Some(tk) = ToolKind::parse(tool_raw) {
                return Ok(Self::from_legacy(raw.session_id, tk, acp_hint, raw.to));
            }
            return Err(serde::de::Error::custom(format!("invalid handoff tool: {tool_raw}")));
        }
        Err(serde::de::Error::missing_field("agent"))
    }
}

// ---------- Dual-read / dual-write JSON helpers for v1/v2 wire structs ----------

/// Normalize an incoming JSON object that may specify `"agent"` (v2) or `"tool"` (v1)
/// so structs carrying both `agent: Option<AgentId>` and legacy `tool: ToolKind` deserialize
/// open/future built-in agents (e.g. `"gemini-cli"`) and custom ACP agents (`"acp:copilot"`)
/// without failing closed `ToolKind` deserialization or losing the custom ACP slug.
pub(crate) fn normalize_open_agent_object(v: &mut Value) -> Result<(), String> {
    let Some(obj) = v.as_object_mut() else {
        return Ok(());
    };
    let acp_hint = obj
        .get("acpAgentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let raw_agent = obj
        .get("agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let raw_tool = obj
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let raw = match (raw_agent, raw_tool) {
        (Some(a), _) => a,
        (None, Some(t)) => {
            // Preserve legacy bare `"tool": "acp"` without slug (old records prior to custom ACP slugs).
            if t == "acp" && acp_hint.is_none() {
                obj.remove("agent");
                return Ok(());
            }
            t
        }
        (None, None) => return Ok(()),
    };

    let kind = SessionKind::parse(&raw, acp_hint.as_deref()).map_err(|e| format!("{e}: {raw}"))?;
    match kind {
        SessionKind::Agent(aid) => {
            let legacy_tool = aid.to_tool_kind().unwrap_or(ToolKind::Acp);
            if let Some(slug) = aid.custom_acp_slug() {
                obj.insert("acpAgentId".into(), Value::String(slug.to_string()));
            }
            obj.insert("agent".into(), Value::String(aid.as_str().to_string()));
            obj.insert("tool".into(), Value::String(legacy_tool.as_str().to_string()));
        }
        SessionKind::Shell | SessionKind::Files | SessionKind::Browser => {
            obj.remove("agent");
            obj.insert("tool".into(), Value::String(kind.as_str().to_string()));
        }
    }
    Ok(())
}

/// Overlay canonical v2 `"agent"` and accurate legacy `"tool"` / `"acpAgentId"` fields onto a
/// serialized JSON object, preserving open built-in IDs (e.g. `"gemini-cli"`) and custom ACP slugs.
pub(crate) fn overlay_open_agent_wire(
    v: &mut Value,
    agent: Option<&AgentId>,
    legacy_tool: ToolKind,
    acp_agent_id: Option<&str>,
) {
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    if let Some(aid) = agent {
        let (legacy_str, slug) = aid.to_legacy_pair();
        obj.insert("agent".into(), Value::String(aid.as_str().to_string()));
        obj.insert("tool".into(), Value::String(legacy_str.to_string()));
        if let Some(slug) = slug {
            obj.insert("acpAgentId".into(), Value::String(slug.to_string()));
        }
    } else {
        if let Ok(kind) = SessionKind::from_tool_kind(legacy_tool, acp_agent_id) {
            obj.insert("agent".into(), Value::String(kind.as_str().to_string()));
        } else {
            // Preserve legacy bare `"tool": "acp"` without slug by omitting `"agent"` so re-loading succeeds.
            obj.remove("agent");
        }
        if let Some(slug) = acp_agent_id.map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("acpAgentId".into(), Value::String(slug.to_string()));
        }
    }
}

/// Compute the canonical `"agent"` wire string for a `(ToolKind, Option<&str>)` pair.
pub(crate) fn canonical_session_kind_str(tool: ToolKind, acp_agent_id: Option<&str>) -> String {
    match SessionKind::from_tool_kind(tool, acp_agent_id) {
        Ok(k) => k.as_str().to_string(),
        Err(_) => tool.as_str().to_string(),
    }
}

#[cfg(test)]
mod tests {
    /// Split source code into lowercase identifier/word tokens (handling snake_case and camelCase)
    /// so short agent slugs such as `"pi"` match standalone words without false positives on
    /// identifiers like `api`, `ApiKey`, `pick`, or `topic`.
    fn identifier_words(src: &str) -> Vec<String> {
        let mut out = Vec::new();
        for chunk in src.split(|c: char| !c.is_ascii_alphanumeric()) {
            if chunk.is_empty() {
                continue;
            }
            let lower_full = chunk.to_ascii_lowercase();
            out.push(lower_full);
            // Also split camelCase, acronym (`ACPClaude`, `PIAdapter`), and digit boundaries (`Claude2Dialect`).
            let bytes = chunk.as_bytes();
            let mut start = 0;
            for i in 1..bytes.len() {
                let prev = bytes[i - 1];
                let cur = bytes[i];
                let next_lower = i + 1 < bytes.len() && bytes[i + 1].is_ascii_lowercase();
                let boundary = (cur.is_ascii_uppercase() && prev.is_ascii_lowercase())
                    || (cur.is_ascii_uppercase() && prev.is_ascii_uppercase() && next_lower)
                    || (cur.is_ascii_digit() != prev.is_ascii_digit());
                if boundary {
                    out.push(chunk[start..i].to_ascii_lowercase());
                    start = i;
                }
            }
            if start > 0 && start < bytes.len() {
                out.push(chunk[start..].to_ascii_lowercase());
            }
        }
        out
    }

    #[test]
    fn agent_proto_contains_zero_concrete_agent_names() {
        let src = include_str!("agent.rs").replace("\r\n", "\n");
        let (prod, _) = src
            .split_once("\n#[cfg(test)]\nmod tests")
            .expect("agent.rs must have #[cfg(test)] mod tests");
        assert!(prod.lines().count() > 600, "guard must cover full agent.rs production code");
        assert!(
            !prod.contains("agent_ids") && !prod.contains("BUILTIN_ALL"),
            "agent.rs must not define hardcoded built-in agent ID lists"
        );
        let words = identifier_words(prod);
        for forbidden in [
            "claude",
            "codex",
            "cursor",
            "kiro",
            "qoder",
            "codebuddy",
            "antigravity",
            "opencode",
            "pi",
            "devin",
            "grok",
        ] {
            assert!(
                !words.iter().any(|w| w == forbidden),
                "crates/proto/src/agent.rs production code must not contain concrete agent name `{forbidden}`"
            );
        }
    }
}
