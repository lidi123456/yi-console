//! Bidirectional v2 ↔ v1 protocol compatibility layer for `yi-client`.
//!
//! When `ClientHub` connects to a legacy v1 remote `yi-agentd` (`protocolVersion < 2`), this module:
//! - Translates outgoing v2 `agents.*` RPCs and parameters (`agent: "acp:<slug>"`) into legacy
//!   v1 `tools.*` / `acp.*` RPCs (`tool: "acp", acpAgentId: "<slug>"`).
//! - Normalizes ALL incoming responses, `bulk_rpc` replies, reconnect `session.backlog` snapshots,
//!   live notifications, and offline `SessionCache` entries into canonical v2 shapes so `app/src`
//!   consumes pure v2 `agents.*` + `AgentCapabilities` + `AgentAuthSchema`.

use serde_json::{json, Value};
use yi_proto::{
    methods, AccountIsolation, AgentAuthMode, AgentAuthSchema, AgentCapabilities, AgentId,
    AgentInfo, AgentLoginFlowSpec, ApiKeyFieldSpec, ApiKeyFormSpec, AppError, BypassRestartPolicy,
    CompactCapability, HistoryCapability, LoginDialogKind, PermissionModesSpec, SessionUsageMode,
    SlashCommandCapability, SteerCapability, ToolKind, UpdateCapability,
};

fn perm_spec(structured: &[&str], terminal: &[&str]) -> PermissionModesSpec {
    PermissionModesSpec {
        structured: structured.iter().map(|s| (*s).to_string()).collect(),
        terminal: terminal.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn update_cap(command: &str, args: &[&str], npm_package: Option<&str>) -> UpdateCapability {
    UpdateCapability {
        can_update: true,
        display_command: Some(command.to_string()),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        npm_package: npm_package.map(str::to_string),
    }
}

/// Synthesize canonical `AgentCapabilities` for a built-in agent when talking to a v1 daemon.
pub fn builtin_capabilities(id: &str) -> AgentCapabilities {
    match ToolKind::parse(id) {
        Some(ToolKind::Claude) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "auto", "plan", "bypass"],
                &["default", "acceptEdits", "auto", "plan", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::OnEnter,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: true,
                allow_slash: true,
                allow_images: true,
            },
            effort: true,
            model_config: false,
            native_fork: true,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Tokens,
            subagent_log_replay: true,
            native_statusline: true,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: true,
            },
            compact: CompactCapability {
                hide_user_bubble: true,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("claude update", &["update"], Some("@anthropic-ai/claude-code")),
            resume_cli_template: Some("claude --resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer".into()),
        },
        Some(ToolKind::Codex) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "auto", "plan", "bypass"],
                &["default", "auto", "plan", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: true,
                allow_slash: true,
                allow_images: true,
            },
            effort: true,
            model_config: false,
            native_fork: true,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Tokens,
            subagent_log_replay: true,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: true,
            },
            compact: CompactCapability {
                hide_user_bubble: true,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: false,
                supports_builtin_review: true,
            },
            update: update_cap("codex update", &["update"], Some("@openai/codex")),
            resume_cli_template: Some("codex resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer2".into()),
        },
        Some(ToolKind::Cursor) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "plan", "bypass"],
                &["default", "plan", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability::default(),
            effort: false,
            model_config: true,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::None,
            subagent_log_replay: false,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: false,
            },
            compact: CompactCapability {
                hide_user_bubble: true,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("cursor-agent update", &["update"], None),
            resume_cli_template: Some("cursor-agent --resume {id}".into()),
            handoff_format_hint_key: None,
        },
        Some(ToolKind::Kiro) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "plan", "bypass"],
                &["default", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: false,
            },
            effort: false,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Credits,
            subagent_log_replay: false,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: false,
            },
            compact: CompactCapability {
                hide_user_bubble: false,
                allow_idle_active: true,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("kiro-cli update", &["update", "--non-interactive"], None),
            resume_cli_template: Some("kiro-cli chat --resume-id {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer3".into()),
        },
        Some(ToolKind::Qoder) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "bypass"],
                &["default", "acceptEdits", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: true,
            },
            effort: false,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Credits,
            subagent_log_replay: false,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: false,
                local_readable: true,
            },
            compact: CompactCapability {
                hide_user_bubble: false,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("qodercli update", &["update"], None),
            resume_cli_template: Some("qodercli --resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer".into()),
        },
        Some(ToolKind::Codebuddy) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "plan", "bypass"],
                &["default", "acceptEdits", "plan", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: true,
            },
            effort: false,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Tokens,
            subagent_log_replay: false,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: false,
                local_readable: false,
            },
            compact: CompactCapability {
                hide_user_bubble: false,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap(
                "codebuddy update",
                &["update"],
                Some("@tencent-ai/codebuddy-code"),
            ),
            resume_cli_template: Some("codebuddy --resume {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer4".into()),
        },
        Some(ToolKind::Antigravity) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "auto", "plan", "bypass"],
                &["default", "acceptEdits", "auto", "plan", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::OnToggle,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: true,
            },
            effort: true,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::Accounts,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Tokens,
            subagent_log_replay: true,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: false,
                local_readable: false,
            },
            compact: CompactCapability {
                hide_user_bubble: true,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("agy update", &["update"], None),
            resume_cli_template: Some("agy --conversation {id}".into()),
            handoff_format_hint_key: None,
        },
        Some(ToolKind::Opencode) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "plan", "bypass"],
                &["default", "bypass"],
            ),
            bypass_restart: BypassRestartPolicy::OnToggle,
            mid_turn_steer: SteerCapability::default(),
            effort: true,
            model_config: false,
            native_fork: false,
            mcp: true,
            auth_mode: AgentAuthMode::ProviderAuth,
            provider_multi_credential: true,
            quota: true,
            session_usage_mode: SessionUsageMode::Tokens,
            subagent_log_replay: false,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: true,
            },
            compact: CompactCapability {
                hide_user_bubble: false,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap("opencode upgrade", &["upgrade"], Some("@opencode/cli")),
            resume_cli_template: Some("opencode -s {id}".into()),
            handoff_format_hint_key: None,
        },
        Some(ToolKind::Pi) => AgentCapabilities {
            structured: true,
            terminal: true,
            permission_modes: perm_spec(
                &["default", "acceptEdits", "plan", "bypass"],
                &["default", "plan"],
            ),
            bypass_restart: BypassRestartPolicy::Never,
            mid_turn_steer: SteerCapability {
                supported: true,
                allow_while_waiting_perm: false,
                allow_slash: false,
                allow_images: true,
            },
            effort: true,
            model_config: false,
            native_fork: true,
            mcp: true,
            auth_mode: AgentAuthMode::ProviderAuth,
            provider_multi_credential: false,
            quota: true,
            session_usage_mode: SessionUsageMode::Tokens,
            subagent_log_replay: false,
            native_statusline: false,
            history: HistoryCapability {
                supported: true,
                local_listable: true,
                local_readable: true,
            },
            compact: CompactCapability {
                hide_user_bubble: true,
                allow_idle_active: false,
            },
            slash_commands: SlashCommandCapability {
                skill_at_zero: true,
                supports_builtin_review: false,
            },
            update: update_cap(
                "pi update",
                &["update"],
                Some("@earendil-works/pi-coding-agent"),
            ),
            resume_cli_template: Some("pi --session {id}".into()),
            handoff_format_hint_key: Some("jsonlOneJsonObjectPer5".into()),
        },
        _ => custom_acp_capabilities(),
    }
}

fn custom_acp_capabilities() -> AgentCapabilities {
    AgentCapabilities {
        structured: true,
        terminal: false,
        permission_modes: perm_spec(&["default", "acceptEdits", "plan", "bypass"], &[]),
        bypass_restart: BypassRestartPolicy::Never,
        mid_turn_steer: SteerCapability::default(),
        effort: true,
        model_config: false,
        native_fork: false,
        mcp: true,
        auth_mode: AgentAuthMode::None,
        provider_multi_credential: false,
        quota: false,
        session_usage_mode: SessionUsageMode::Tokens,
        subagent_log_replay: false,
        native_statusline: false,
        history: HistoryCapability {
            supported: false,
            local_listable: false,
            local_readable: false,
        },
        compact: CompactCapability {
            hide_user_bubble: false,
            allow_idle_active: false,
        },
        slash_commands: SlashCommandCapability {
            skill_at_zero: true,
            supports_builtin_review: false,
        },
        update: UpdateCapability::default(),
        resume_cli_template: None,
        handoff_format_hint_key: None,
    }
}

/// Built-in display name for synthesizing v1 `ToolInfo` entries into v2 `AgentInfo`.
fn builtin_display_name(id: &str) -> String {
    match ToolKind::parse(id) {
        Some(ToolKind::Claude) => "Claude Code".into(),
        Some(ToolKind::Codex) => "Codex".into(),
        Some(ToolKind::Cursor) => "Cursor".into(),
        Some(ToolKind::Kiro) => "Kiro".into(),
        Some(ToolKind::Qoder) => "Qoder".into(),
        Some(ToolKind::Codebuddy) => "CodeBuddy".into(),
        Some(ToolKind::Antigravity) => "Antigravity".into(),
        Some(ToolKind::Opencode) => "OpenCode".into(),
        Some(ToolKind::Pi) => "Pi".into(),
        _ => id.to_string(),
    }
}

/// Synthesize canonical `AgentAuthSchema` for built-in multi-account agents when talking to a v1 daemon.
pub fn builtin_auth_schema(id: &str) -> Option<AgentAuthSchema> {
    let s = match ToolKind::parse(id) {
        Some(ToolKind::Claude) => AgentAuthSchema {
            oauth_label_key: "authOauth".into(),
            api_key_label_key: "authApiKey".into(),
            isolation_chip_key: None,
            login_flows: vec![AgentLoginFlowSpec {
                id: "oauth".into(),
                mode: None,
                dialog_kind: LoginDialogKind::Paste,
                title_key: "optLoginClaude".into(),
                subtitle_key: Some("optLoginClaudeSub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            }],
            relogin_mode: None,
            api_key_form: Some(ApiKeyFormSpec {
                key: ApiKeyFieldSpec {
                    env: Some("ANTHROPIC_API_KEY".into()),
                    label: None,
                    title_key: None,
                    placeholder: Some("sk-ant-…".into()),
                    advanced: false,
                },
                base_url: Some(ApiKeyFieldSpec {
                    env: Some("ANTHROPIC_BASE_URL".into()),
                    label: None,
                    title_key: None,
                    placeholder: Some("https://api.anthropic.com".into()),
                    advanced: false,
                }),
                model: Some(ApiKeyFieldSpec {
                    env: Some("ANTHROPIC_MODEL".into()),
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: false,
                }),
                auth_token: Some(ApiKeyFieldSpec {
                    env: Some("ANTHROPIC_AUTH_TOKEN".into()),
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: true,
                }),
                supports_provider: false,
                key_only: false,
                hint_key: None,
                name_title_key: None,
                add_title_key: None,
                add_subtitle_key: Some("optApiKeyClaudeSub".into()),
            }),
            supports_convert: false,
            supports_endpoint_test: true,
        },
        Some(ToolKind::Codex) => AgentAuthSchema {
            oauth_label_key: "authChatgpt".into(),
            api_key_label_key: "authApiKey".into(),
            isolation_chip_key: None,
            login_flows: vec![
                AgentLoginFlowSpec {
                    id: "device_auth".into(),
                    mode: Some("device_auth".into()),
                    dialog_kind: LoginDialogKind::Device,
                    title_key: "optLoginCodexDevice".into(),
                    subtitle_key: Some("optLoginCodexDeviceSub".into()),
                    icon: "key".into(),
                    local_only: false,
                    terminal_command: None,
                    terminal_title_key: None,
                    terminal_step_key: None,
                    terminal_note_key: None,
                },
                AgentLoginFlowSpec {
                    id: "interactive".into(),
                    mode: Some("interactive".into()),
                    dialog_kind: LoginDialogKind::Paste,
                    title_key: "optLoginCodexBrowser".into(),
                    subtitle_key: Some("optLoginCodexBrowserSub".into()),
                    icon: "external".into(),
                    local_only: true,
                    terminal_command: None,
                    terminal_title_key: None,
                    terminal_step_key: None,
                    terminal_note_key: None,
                },
            ],
            relogin_mode: Some("device_auth".into()),
            api_key_form: Some(ApiKeyFormSpec {
                key: ApiKeyFieldSpec {
                    env: Some("OPENAI_API_KEY".into()),
                    label: None,
                    title_key: None,
                    placeholder: Some("sk-…".into()),
                    advanced: false,
                },
                base_url: Some(ApiKeyFieldSpec {
                    env: None,
                    label: None,
                    title_key: None,
                    placeholder: Some("https://api.openai.com/v1".into()),
                    advanced: false,
                }),
                model: Some(ApiKeyFieldSpec {
                    env: None,
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: true,
                }),
                auth_token: None,
                supports_provider: true,
                key_only: false,
                hint_key: None,
                name_title_key: None,
                add_title_key: Some("optApiKeyCodex".into()),
                add_subtitle_key: Some("optApiKeyCodexSub".into()),
            }),
            supports_convert: true,
            supports_endpoint_test: true,
        },
        Some(ToolKind::Cursor) => AgentAuthSchema {
            oauth_label_key: "authOauth".into(),
            api_key_label_key: "authCursorApiKey".into(),
            isolation_chip_key: None,
            login_flows: vec![AgentLoginFlowSpec {
                id: "oauth".into(),
                mode: None,
                dialog_kind: LoginDialogKind::Link,
                title_key: "optLoginCursor".into(),
                subtitle_key: Some("optLoginCursorSub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            }],
            relogin_mode: None,
            api_key_form: Some(ApiKeyFormSpec {
                key: ApiKeyFieldSpec {
                    env: None,
                    label: Some("CURSOR_API_KEY".into()),
                    title_key: None,
                    placeholder: Some("crsr_… / key_…".into()),
                    advanced: false,
                },
                base_url: Some(ApiKeyFieldSpec {
                    env: Some("CURSOR_API_ENDPOINT".into()),
                    label: None,
                    title_key: Some("fieldEndpoint".into()),
                    placeholder: Some("https://api2.cursor.sh".into()),
                    advanced: true,
                }),
                model: None,
                auth_token: Some(ApiKeyFieldSpec {
                    env: Some("CURSOR_AUTH_TOKEN".into()),
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: true,
                }),
                supports_provider: false,
                key_only: false,
                hint_key: Some("cursorKeyHint".into()),
                name_title_key: Some("fieldNameCursor".into()),
                add_title_key: None,
                add_subtitle_key: Some("optApiKeyCursorSub".into()),
            }),
            supports_convert: false,
            supports_endpoint_test: false,
        },
        Some(ToolKind::Kiro) => AgentAuthSchema {
            oauth_label_key: "authOauth".into(),
            api_key_label_key: "authApiKey".into(),
            isolation_chip_key: None,
            login_flows: vec![
                AgentLoginFlowSpec {
                    id: "device".into(),
                    mode: None,
                    dialog_kind: LoginDialogKind::Device,
                    title_key: "optLoginKiro".into(),
                    subtitle_key: Some("optLoginKiroSub".into()),
                    icon: "key".into(),
                    local_only: false,
                    terminal_command: None,
                    terminal_title_key: None,
                    terminal_step_key: None,
                    terminal_note_key: None,
                },
                AgentLoginFlowSpec {
                    id: "terminal".into(),
                    mode: None,
                    dialog_kind: LoginDialogKind::Terminal,
                    title_key: "optKiroTerminal".into(),
                    subtitle_key: Some("optKiroTerminalSub".into()),
                    icon: "terminal".into(),
                    local_only: false,
                    terminal_command: Some("kiro-cli login".into()),
                    terminal_title_key: Some("terminalTitleKiro".into()),
                    terminal_step_key: Some("terminalStep2Kiro".into()),
                    terminal_note_key: Some("kiroTerminalNote".into()),
                },
            ],
            relogin_mode: None,
            api_key_form: Some(ApiKeyFormSpec {
                key: ApiKeyFieldSpec {
                    env: Some("KIRO_API_KEY".into()),
                    label: Some("KIRO_API_KEY".into()),
                    title_key: None,
                    placeholder: None,
                    advanced: false,
                },
                base_url: None,
                model: None,
                auth_token: None,
                supports_provider: false,
                key_only: true,
                hint_key: None,
                name_title_key: None,
                add_title_key: None,
                add_subtitle_key: None,
            }),
            supports_convert: false,
            supports_endpoint_test: false,
        },
        Some(ToolKind::Qoder) => AgentAuthSchema {
            oauth_label_key: "authOauth".into(),
            api_key_label_key: "authApiKey".into(),
            isolation_chip_key: None,
            login_flows: vec![AgentLoginFlowSpec {
                id: "oauth".into(),
                mode: None,
                dialog_kind: LoginDialogKind::Link,
                title_key: "optLoginQoder".into(),
                subtitle_key: Some("optLoginQoderSub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            }],
            relogin_mode: None,
            api_key_form: Some(ApiKeyFormSpec {
                key: ApiKeyFieldSpec {
                    env: Some("QODER_PERSONAL_ACCESS_TOKEN".into()),
                    label: Some("Personal Access Token".into()),
                    title_key: None,
                    placeholder: None,
                    advanced: false,
                },
                base_url: None,
                model: None,
                auth_token: None,
                supports_provider: false,
                key_only: true,
                hint_key: None,
                name_title_key: None,
                add_title_key: Some("optApiKeyQoder".into()),
                add_subtitle_key: None,
            }),
            supports_convert: false,
            supports_endpoint_test: false,
        },
        Some(ToolKind::Codebuddy) => AgentAuthSchema {
            oauth_label_key: "authOauth".into(),
            api_key_label_key: "authApiKey".into(),
            isolation_chip_key: Some("chipSharedIde".into()),
            login_flows: vec![AgentLoginFlowSpec {
                id: "terminal".into(),
                mode: None,
                dialog_kind: LoginDialogKind::Terminal,
                title_key: "optCodebuddyTerminal".into(),
                subtitle_key: Some("optCodebuddyTerminalSub".into()),
                icon: "terminal".into(),
                local_only: false,
                terminal_command: Some("codebuddy".into()),
                terminal_title_key: Some("terminalTitleCodebuddy".into()),
                terminal_step_key: Some("terminalStep2Codebuddy".into()),
                terminal_note_key: Some("codebuddyIdeNote".into()),
            }],
            relogin_mode: None,
            api_key_form: Some(ApiKeyFormSpec {
                key: ApiKeyFieldSpec {
                    env: Some("CODEBUDDY_API_KEY".into()),
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: false,
                },
                base_url: Some(ApiKeyFieldSpec {
                    env: Some("CODEBUDDY_BASE_URL".into()),
                    label: None,
                    title_key: None,
                    placeholder: Some("https://…".into()),
                    advanced: false,
                }),
                model: Some(ApiKeyFieldSpec {
                    env: Some("CODEBUDDY_MODEL".into()),
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: true,
                }),
                auth_token: Some(ApiKeyFieldSpec {
                    env: Some("CODEBUDDY_AUTH_TOKEN".into()),
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: true,
                }),
                supports_provider: false,
                key_only: false,
                hint_key: None,
                name_title_key: None,
                add_title_key: None,
                add_subtitle_key: None,
            }),
            supports_convert: false,
            supports_endpoint_test: false,
        },
        Some(ToolKind::Antigravity) => AgentAuthSchema {
            oauth_label_key: "authGoogle".into(),
            api_key_label_key: "authApiKey".into(),
            isolation_chip_key: None,
            login_flows: vec![AgentLoginFlowSpec {
                id: "oauth".into(),
                mode: None,
                dialog_kind: LoginDialogKind::Paste,
                title_key: "optLoginAgy".into(),
                subtitle_key: Some("optLoginAgySub".into()),
                icon: "key".into(),
                local_only: false,
                terminal_command: None,
                terminal_title_key: None,
                terminal_step_key: None,
                terminal_note_key: None,
            }],
            relogin_mode: None,
            api_key_form: Some(ApiKeyFormSpec {
                key: ApiKeyFieldSpec {
                    env: Some("GEMINI_API_KEY".into()),
                    label: Some("Gemini API Key".into()),
                    title_key: None,
                    placeholder: Some("AIza…".into()),
                    advanced: false,
                },
                base_url: Some(ApiKeyFieldSpec {
                    env: Some("GOOGLE_GEMINI_BASE_URL".into()),
                    label: None,
                    title_key: None,
                    placeholder: Some("https://generativelanguage.googleapis.com".into()),
                    advanced: true,
                }),
                model: Some(ApiKeyFieldSpec {
                    env: Some("GEMINI_MODEL".into()),
                    label: None,
                    title_key: None,
                    placeholder: None,
                    advanced: true,
                }),
                auth_token: None,
                supports_provider: false,
                key_only: false,
                hint_key: None,
                name_title_key: None,
                add_title_key: Some("optApiKeyAgy".into()),
                add_subtitle_key: Some("optApiKeyAgySub".into()),
            }),
            supports_convert: false,
            supports_endpoint_test: true,
        },
        _ => return None,
    };
    Some(s)
}

/// Synthesize a v2 `Vec<AgentInfo>` JSON array from legacy v1 `tools` and `acpAgents` arrays.
pub fn synthesize_agents(tools: Option<&Value>, acp_agents: Option<&Value>) -> Value {
    let mut out: Vec<AgentInfo> = Vec::new();
    if let Some(arr) = tools.and_then(Value::as_array) {
        for item in arr {
            let Some(kind) = item["kind"].as_str() else {
                continue;
            };
            // Skip non-AI workspace tools and placeholder "acp"
            if matches!(kind, "shell" | "files" | "browser" | "acp") {
                continue;
            }
            let Ok(id) = AgentId::try_new(kind) else {
                continue;
            };
            let oauth_isolation = item
                .get("oauthIsolation")
                .and_then(|v| serde_json::from_value::<AccountIsolation>(v.clone()).ok())
                .unwrap_or(match ToolKind::parse(kind) {
                    Some(ToolKind::Claude | ToolKind::Codex | ToolKind::Qoder) => AccountIsolation::Isolated,
                    _ => AccountIsolation::HostActive,
                });
            out.push(AgentInfo {
                id,
                display_name: builtin_display_name(kind),
                custom: false,
                enabled: true,
                available: item["available"].as_bool().unwrap_or(false),
                path: item["path"].as_str().map(str::to_string),
                version: item["version"].as_str().map(str::to_string),
                color: None,
                login_hint: None,
                oauth_isolation,
                account_count: item["accountCount"].as_u64().unwrap_or(0) as usize,
                active_account_id: item["activeAccountId"].as_str().map(str::to_string),
                active_account_label: item["activeAccountLabel"].as_str().map(str::to_string),
                capabilities: builtin_capabilities(kind),
            });
        }
    }
    if let Some(arr) = acp_agents.and_then(Value::as_array) {
        for item in arr {
            let Some(slug) = item["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let Ok(id) = AgentId::custom_acp(slug) else {
                continue;
            };
            let display_name = item["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(slug)
                .to_string();
            out.push(AgentInfo {
                id,
                display_name,
                custom: true,
                enabled: item["enabled"].as_bool().unwrap_or(true),
                available: item["available"].as_bool().unwrap_or(false),
                path: item["path"].as_str().map(str::to_string),
                version: item["version"].as_str().map(str::to_string),
                color: item["color"].as_str().map(str::to_string),
                login_hint: item["loginHint"].as_str().map(str::to_string),
                oauth_isolation: AccountIsolation::HostActive,
                account_count: 0,
                active_account_id: None,
                active_account_label: None,
                capabilities: custom_acp_capabilities(),
            });
        }
    }
    serde_json::to_value(out).unwrap_or_else(|_| json!([]))
}

/// Map a v2 `agents.*` RPC method name to its legacy v1 `tools.*` / `acp.*` equivalent.
pub fn downgrade_method(method: &str) -> &str {
    match method {
        methods::AGENTS_DETECT => methods::TOOLS_DETECT,
        methods::AGENTS_CUSTOM_TEST => methods::ACP_TEST,
        methods::AGENTS_MODELS => methods::TOOLS_MODELS,
        methods::AGENTS_MODEL_CONFIG => methods::TOOLS_MODEL_CONFIG,
        methods::AGENTS_QUOTA => methods::TOOLS_QUOTA,
        methods::AGENTS_QUOTAS => methods::TOOLS_QUOTAS,
        methods::AGENTS_LATEST => methods::TOOLS_LATEST,
        methods::AGENTS_UPDATE => methods::TOOLS_UPDATE,
        methods::AGENTS_ACCOUNTS_LIST => methods::TOOLS_ACCOUNTS_LIST,
        methods::AGENTS_ACCOUNTS_CAPTURE => methods::TOOLS_ACCOUNTS_CAPTURE,
        methods::AGENTS_ACCOUNTS_SAVE => methods::TOOLS_ACCOUNTS_SAVE,
        methods::AGENTS_ACCOUNTS_DELETE => methods::TOOLS_ACCOUNTS_DELETE,
        methods::AGENTS_ACCOUNTS_ACTIVATE => methods::TOOLS_ACCOUNTS_ACTIVATE,
        methods::AGENTS_ACCOUNTS_SET_POLICY => methods::TOOLS_ACCOUNTS_SET_POLICY,
        methods::AGENTS_ACCOUNTS_LOGIN_START => methods::TOOLS_ACCOUNTS_LOGIN_START,
        methods::AGENTS_ACCOUNTS_LOGIN_INPUT => methods::TOOLS_ACCOUNTS_LOGIN_INPUT,
        methods::AGENTS_ACCOUNTS_LOGIN_CANCEL => methods::TOOLS_ACCOUNTS_LOGIN_CANCEL,
        methods::AGENTS_ACCOUNTS_EXPORT => methods::TOOLS_ACCOUNTS_EXPORT,
        methods::AGENTS_ACCOUNTS_REVEAL => methods::TOOLS_ACCOUNTS_REVEAL,
        methods::AGENTS_ACCOUNTS_IMPORT => methods::TOOLS_ACCOUNTS_IMPORT,
        methods::AGENTS_ACCOUNTS_CONVERT => methods::TOOLS_ACCOUNTS_CONVERT,
        methods::AGENTS_ACCOUNTS_REORDER => methods::TOOLS_ACCOUNTS_REORDER,
        methods::AGENTS_ACCOUNTS_TEST => methods::TOOLS_ACCOUNTS_TEST,
        methods::AGENTS_ACCOUNTS_PROVIDERS_LIST => methods::TOOLS_ACCOUNTS_PROVIDERS_LIST,
        methods::AGENTS_ACCOUNTS_PROVIDERS_SAVE_KEY => methods::TOOLS_ACCOUNTS_PROVIDERS_SAVE_KEY,
        methods::AGENTS_ACCOUNTS_PROVIDERS_SWITCH => methods::TOOLS_ACCOUNTS_PROVIDERS_SWITCH,
        methods::AGENTS_ACCOUNTS_PROVIDERS_REMOVE => methods::TOOLS_ACCOUNTS_PROVIDERS_REMOVE,
        methods::AGENTS_ACCOUNTS_PROVIDERS_EXPORT => methods::TOOLS_ACCOUNTS_PROVIDERS_EXPORT,
        methods::AGENTS_ACCOUNTS_PROVIDERS_IMPORT => methods::TOOLS_ACCOUNTS_PROVIDERS_IMPORT,
        methods::AGENTS_ACCOUNTS_PROVIDERS_LOGIN_START => {
            methods::TOOLS_ACCOUNTS_PROVIDERS_LOGIN_START
        }
        methods::AGENTS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL => {
            methods::TOOLS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL
        }
        other => other,
    }
}

/// Split an agent/session kind string into legacy `(tool, Option<acpAgentId>)`.
pub fn split_legacy_pair(agent: &str) -> (&str, Option<&str>) {
    if let Some(slug) = agent.strip_prefix("acp:") {
        if !slug.is_empty() {
            return ("acp", Some(slug));
        }
    }
    (agent, None)
}

/// Build canonical v2 `agent` string from legacy `(tool, acpAgentId)` JSON fields.
pub fn derive_agent_from_legacy(obj: &serde_json::Map<String, Value>) -> Option<String> {
    if let Some(a) = obj.get("agent").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Some(a.to_string());
    }
    let tool = obj.get("tool").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    if tool == "acp" {
        if let Some(slug) = obj
            .get("acpAgentId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("acp:{slug}"));
        }
    }
    Some(tool.to_string())
}

/// Validate whether an outgoing v2 RPC request can be faithfully downgraded to a legacy v1 daemon.
/// Rejects v2-only semantics that would silently widen or lose scope on v1 (such as scoping an MCP
/// server to a specific custom ACP agent `acp:<slug>`).
pub fn validate_v1_downgrade(method: &str, params: &Value) -> Result<(), AppError> {
    if method == methods::SETTINGS_SET {
        if let Some(servers) = params.get("mcpServers").and_then(Value::as_array) {
            for srv in servers {
                let Some(so) = srv.as_object() else {
                    continue;
                };
                let Some(agents) = so.get("agents").and_then(Value::as_array) else {
                    continue;
                };
                let specific_acp: Vec<&str> = agents
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|a| a.starts_with("acp:"))
                    .collect();
                if !specific_acp.is_empty() {
                    let name = so.get("name").and_then(Value::as_str).unwrap_or("");
                    let list = specific_acp.join(", ");
                    return Err(AppError::unsupported(
                        "mcp.specificAcpRequiresV2Daemon",
                        format!(
                            "MCP server \"{name}\" targets specific custom ACP agent(s) ({list}), which requires upgrading this host's daemon (legacy hosts only support matching all custom ACP agents)"
                        ),
                    )
                    .param("name", name)
                    .param("agents", list));
                }
            }
        }
    }
    Ok(())
}

/// Downgrade outgoing v2 request params so a legacy v1 remote daemon understands them.
pub fn downgrade_params(method: &str, mut params: Value) -> Value {
    let Some(obj) = params.as_object_mut() else {
        return params;
    };
    if let Some(agent) = obj.get("agent").and_then(Value::as_str).map(str::to_string) {
        let (tool, acp_slug) = split_legacy_pair(&agent);
        if !obj.contains_key("tool") || obj["tool"].is_null() {
            obj.insert("tool".into(), json!(tool));
        }
        if let Some(slug) = acp_slug {
            if !obj.contains_key("acpAgentId") || obj["acpAgentId"].is_null() {
                obj.insert("acpAgentId".into(), json!(slug));
            }
        }
    }
    if let Some(target_agent) = obj
        .get("targetAgent")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let (tool, acp_slug) = split_legacy_pair(&target_agent);
        if !obj.contains_key("targetTool") || obj["targetTool"].is_null() {
            obj.insert("targetTool".into(), json!(tool));
        }
        if let Some(slug) = acp_slug {
            if !obj.contains_key("acpAgentId") || obj["acpAgentId"].is_null() {
                obj.insert("acpAgentId".into(), json!(slug));
            }
        }
    }
    if let Some(arr) = obj.get("agents").and_then(Value::as_array).cloned() {
        if !obj.contains_key("tools") || obj["tools"].is_null() {
            let tools: Vec<Value> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(|a| json!(split_legacy_pair(a).0))
                .collect();
            obj.insert("tools".into(), Value::Array(tools));
        }
    }
    if method == methods::HISTORY_IMPORT {
        if let Some(items) = obj.get_mut("items").and_then(Value::as_array_mut) {
            for item in items {
                if let Some(io) = item.as_object_mut() {
                    if let Some(agent) = io.get("agent").and_then(Value::as_str).map(str::to_string)
                    {
                        let (tool, acp_slug) = split_legacy_pair(&agent);
                        if !io.contains_key("tool") || io["tool"].is_null() {
                            io.insert("tool".into(), json!(tool));
                        }
                        if let Some(slug) = acp_slug {
                            if !io.contains_key("acpAgentId") || io["acpAgentId"].is_null() {
                                io.insert("acpAgentId".into(), json!(slug));
                            }
                        }
                    }
                }
            }
        }
    }
    if method == methods::SETTINGS_SET {
        // Mirror `agents` map into `tools` map (replacing stale keys so deletions propagate)
        // and replace `mcpServers[].tools` from `mcpServers[].agents`.
        if let Some(agents_map) = obj.get("agents").and_then(Value::as_object).cloned() {
            let mut next_tools = serde_json::Map::new();
            for (k, v) in agents_map {
                if !k.starts_with("acp:") {
                    next_tools.insert(k, v);
                }
            }
            obj.insert("tools".into(), Value::Object(next_tools));
        }
        if let Some(servers) = obj.get_mut("mcpServers").and_then(Value::as_array_mut) {
            for srv in servers {
                if let Some(so) = srv.as_object_mut() {
                    if let Some(agents) = so.get("agents").and_then(Value::as_array).cloned() {
                        if !agents.is_empty() {
                            let existing_has_acp = so
                                .get("tools")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some("acp")));
                            let mut seen = std::collections::HashSet::new();
                            let mut tools = Vec::new();
                            for a in agents.iter().filter_map(Value::as_str) {
                                // Never widen a specific custom ACP agent (`acp:<slug>`) into the
                                // legacy all-ACP wildcard `"acp"`.
                                if a.starts_with("acp:") {
                                    continue;
                                }
                                let legacy = split_legacy_pair(a).0;
                                if seen.insert(legacy) {
                                    tools.push(json!(legacy));
                                }
                            }
                            if existing_has_acp && seen.insert("acp") {
                                tools.push(json!("acp"));
                            }
                            so.insert("tools".into(), Value::Array(tools));
                        } else if !so.contains_key("tools") {
                            so.insert("tools".into(), Value::Array(Vec::new()));
                        }
                        // When `agents` is empty and `tools` is present: keep `tools` intact so
                        // `tools: []` (all), `tools: ["acp"]` (wildcard), and legacy editors that
                        // only mutate `tools` all round-trip faithfully to v1 hosts.
                    }
                }
            }
        }
    }
    params
}

/// Ensure a JSON object with `tool` (+ optional `acpAgentId`) also exposes canonical v2 `agent`.
pub fn ensure_agent_field(v: &mut Value) {
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    if obj.get("agent").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        return;
    }
    if let Some(agent) = derive_agent_from_legacy(obj) {
        obj.insert("agent".into(), Value::String(agent));
    }
}

/// Populate default `uiHints` on legacy v1 `ProviderAuthSummary` payloads that omit them.
fn fill_provider_ui_hints(v: &mut Value) {
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    if !obj.contains_key("catalog") || !obj.contains_key("credentials") {
        return;
    }
    if obj.get("uiHints").is_some_and(|h| !h.is_null()) {
        return;
    }
    let agent = obj
        .get("agent")
        .and_then(Value::as_str)
        .or_else(|| obj.get("tool").and_then(Value::as_str))
        .unwrap_or("");
    let hints = match ToolKind::parse(agent) {
        Some(ToolKind::Opencode) => json!({
            "emptyDescKey": "providerEmptyDesc",
            "importPlaceholderKey": "providerImportPlaceholder",
            "cliLoginCommand": "opencode auth login {provider}",
        }),
        Some(ToolKind::Pi) => json!({
            "emptyDescKey": "providerEmptyDescPi",
            "importPlaceholderKey": "providerImportPlaceholderPi",
            "cliLoginCommand": "pi auth login {provider}",
        }),
        _ => return,
    };
    obj.insert("uiHints".into(), hints);
}

/// Normalize a single `Event` JSON object (specifically `Handoff` events and any nested session info).
pub fn normalize_event(ev: &mut Value) {
    let Some(obj) = ev.as_object_mut() else {
        return;
    };
    if obj.get("kind").and_then(Value::as_str) == Some("handoff") {
        ensure_agent_field(ev);
    }
}

/// Normalize an array of `Event` JSON objects (used by `session.subscribe`, `session.history`,
/// `session.backlog`, `session.taskEvents`, and offline `SessionCache`).
pub fn normalize_events(events: &mut [Value]) {
    for ev in events {
        normalize_event(ev);
    }
}

fn normalize_events_field(v: &mut Value) {
    if let Some(arr) = v.get_mut("events").and_then(Value::as_array_mut) {
        normalize_events(arr);
    }
}

/// Normalize a `hello` response so `hello["agents"]` is always present.
pub fn normalize_hello(mut hello: Value) -> Value {
    if let Some(obj) = hello.as_object_mut() {
        let missing_agents = !obj.get("agents").is_some_and(Value::is_array);
        if missing_agents {
            let synthesized = synthesize_agents(obj.get("tools"), obj.get("acpAgents"));
            obj.insert("agents".into(), synthesized);
        }
    }
    hello
}

fn normalize_account_summary(item: &mut Value) {
    ensure_agent_field(item);
    let agent_id = item["agent"]
        .as_str()
        .or_else(|| item["tool"].as_str())
        .map(str::to_string);
    if let Some(accounts) = item.get_mut("accounts").and_then(Value::as_array_mut) {
        for acc in accounts {
            ensure_agent_field(acc);
        }
    }
    if let Some(obj) = item.as_object_mut() {
        let missing_schema = !obj.get("authSchema").is_some_and(Value::is_object);
        if missing_schema {
            if let Some(id) = agent_id.as_deref() {
                if let Some(schema) = builtin_auth_schema(id) {
                    if let Ok(val) = serde_json::to_value(schema) {
                        obj.insert("authSchema".into(), val);
                    }
                }
            }
        }
    }
}

/// Normalize any RPC response (including `bulk_rpc` replies) into canonical v2 shape.
/// Safe and idempotent on both v1 and v2 responses.
pub fn normalize_response(method: &str, r: Value) -> Value {
    normalize_response_with_context(method, r, None)
}

/// Normalize an RPC response with optional cached `hello.acpAgents` context (used to preserve
/// custom ACP agents when upgrading v1 `tools.latest` replies that only contain built-in tools).
pub fn normalize_response_with_context(
    method: &str,
    r: Value,
    cached_hello_acp: Option<&Value>,
) -> Value {
    normalize_response_for_proto(method, r, 1, cached_hello_acp)
}

/// Protocol-aware variant of [`normalize_response_with_context`]. When `peer_proto >= 2`, the daemon
/// already emits canonical v2 `Event` arrays (including upgraded legacy `handoff` rows), so we skip
/// scanning potentially multi-hundred-element `events` arrays.
pub fn normalize_response_for_proto(
    method: &str,
    mut r: Value,
    peer_proto: u32,
    cached_hello_acp: Option<&Value>,
) -> Value {
    match method {
        methods::HELLO => normalize_hello(r),
        methods::SESSION_LIST => {
            if let Some(arr) = r.as_array_mut() {
                for s in arr {
                    ensure_agent_field(s);
                }
            }
            r
        }
        methods::SESSION_SUBSCRIBE | methods::SESSION_HISTORY => {
            if peer_proto < 2 {
                if let Some(info) = r.get_mut("info") {
                    ensure_agent_field(info);
                }
                if let Some(sess) = r.get_mut("session") {
                    ensure_agent_field(sess);
                }
                normalize_events_field(&mut r);
            }
            r
        }
        methods::SESSION_TASK_EVENTS => {
            if peer_proto < 2 {
                ensure_agent_field(&mut r);
                normalize_events_field(&mut r);
            }
            r
        }
        methods::HISTORY_LIST => {
            if let Some(arr) = r.as_array_mut() {
                for entry in arr {
                    ensure_agent_field(entry);
                }
            } else if let Some(obj) = r.as_object_mut() {
                for key in ["entries", "items"] {
                    if let Some(entries) = obj.get_mut(key).and_then(Value::as_array_mut) {
                        for entry in entries {
                            ensure_agent_field(entry);
                        }
                    }
                }
            }
            r
        }
        methods::HISTORY_IMPORT => {
            if let Some(arr) = r.as_array_mut() {
                for item in arr {
                    ensure_agent_field(item);
                    if let Some(sess) = item.get_mut("session") {
                        ensure_agent_field(sess);
                    }
                }
            } else if let Some(obj) = r.as_object_mut() {
                for key in ["results", "sessions"] {
                    if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                        for item in arr {
                            ensure_agent_field(item);
                            if let Some(sess) = item.get_mut("session") {
                                ensure_agent_field(sess);
                            }
                        }
                    }
                }
            }
            r
        }
        methods::STATS_USAGE => {
            if let Some(daily) = r.get_mut("daily").and_then(Value::as_array_mut) {
                for row in daily {
                    ensure_agent_field(row);
                }
            }
            if let Some(summary) = r.get_mut("summary").and_then(Value::as_object_mut) {
                if !summary.contains_key("topModelAgent") || summary["topModelAgent"].is_null() {
                    if let Some(t) = summary.get("topModelTool").cloned() {
                        summary.insert("topModelAgent".into(), t);
                    }
                }
            }
            r
        }
        methods::AGENTS_ACCOUNTS_LIST | methods::TOOLS_ACCOUNTS_LIST => {
            if let Some(obj) = r.as_object_mut() {
                if !obj.contains_key("agents") || !obj["agents"].is_array() {
                    if let Some(tools) = obj.get("tools").cloned() {
                        obj.insert("agents".into(), tools);
                    }
                }
                for key in ["agents", "tools"] {
                    if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                        for item in arr {
                            normalize_account_summary(item);
                        }
                    }
                }
                if let Some(logins) = obj.get_mut("logins").and_then(Value::as_array_mut) {
                    for l in logins {
                        ensure_agent_field(l);
                    }
                }
            }
            r
        }
        methods::AGENTS_ACCOUNTS_CAPTURE
        | methods::TOOLS_ACCOUNTS_CAPTURE
        | methods::AGENTS_ACCOUNTS_SAVE
        | methods::TOOLS_ACCOUNTS_SAVE
        | methods::AGENTS_ACCOUNTS_CONVERT
        | methods::TOOLS_ACCOUNTS_CONVERT
        | methods::AGENTS_ACCOUNTS_LOGIN_START
        | methods::TOOLS_ACCOUNTS_LOGIN_START
        | methods::AGENTS_ACCOUNTS_LOGIN_INPUT
        | methods::TOOLS_ACCOUNTS_LOGIN_INPUT
        | methods::AGENTS_ACCOUNTS_LOGIN_CANCEL
        | methods::TOOLS_ACCOUNTS_LOGIN_CANCEL
        | methods::AGENTS_ACCOUNTS_PROVIDERS_LIST
        | methods::TOOLS_ACCOUNTS_PROVIDERS_LIST
        | methods::AGENTS_ACCOUNTS_PROVIDERS_SAVE_KEY
        | methods::TOOLS_ACCOUNTS_PROVIDERS_SAVE_KEY
        | methods::AGENTS_ACCOUNTS_PROVIDERS_SWITCH
        | methods::TOOLS_ACCOUNTS_PROVIDERS_SWITCH
        | methods::AGENTS_ACCOUNTS_PROVIDERS_REMOVE
        | methods::TOOLS_ACCOUNTS_PROVIDERS_REMOVE
        | methods::AGENTS_ACCOUNTS_PROVIDERS_IMPORT
        | methods::TOOLS_ACCOUNTS_PROVIDERS_IMPORT
        | methods::AGENTS_ACCOUNTS_PROVIDERS_LOGIN_START
        | methods::TOOLS_ACCOUNTS_PROVIDERS_LOGIN_START
        | methods::AGENTS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL
        | methods::TOOLS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL => {
            ensure_agent_field(&mut r);
            fill_provider_ui_hints(&mut r);
            if let Some(logins) = r.get_mut("logins").and_then(Value::as_array_mut) {
                for item in logins {
                    ensure_agent_field(item);
                }
            }
            if let Some(summary) = r.get_mut("summary") {
                ensure_agent_field(summary);
                fill_provider_ui_hints(summary);
                if let Some(logins) = summary.get_mut("logins").and_then(Value::as_array_mut) {
                    for item in logins {
                        ensure_agent_field(item);
                    }
                }
            }
            r
        }
        methods::AGENTS_QUOTA | methods::TOOLS_QUOTA => {
            ensure_agent_field(&mut r);
            r
        }
        methods::AGENTS_QUOTAS | methods::TOOLS_QUOTAS => {
            if let Some(obj) = r.as_object_mut() {
                if !obj.contains_key("agents") || !obj["agents"].is_array() {
                    if let Some(tools) = obj.get("tools").cloned() {
                        obj.insert("agents".into(), tools);
                    }
                }
                for key in ["agents", "tools"] {
                    if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                        for item in arr {
                            ensure_agent_field(item);
                        }
                    }
                }
            }
            r
        }
        methods::SEARCH_MESSAGES => {
            if let Some(arr) = r.as_array_mut() {
                for hit in arr {
                    ensure_agent_field(hit);
                }
            }
            r
        }
        methods::REVIEW_FINDINGS_GET => {
            ensure_agent_field(&mut r);
            r
        }
        methods::REVIEW_START => {
            if let Some(sess) = r.get_mut("session") {
                ensure_agent_field(sess);
            }
            r
        }
        methods::AGENTS_LATEST | methods::TOOLS_LATEST => {
            if let Some(obj) = r.as_object_mut() {
                if !obj.contains_key("agents") || !obj["agents"].is_object() {
                    if let Some(tools) = obj.get("tools").cloned() {
                        obj.insert("agents".into(), tools);
                    }
                }
                if !obj.contains_key("agentsInfo") || !obj["agentsInfo"].is_array() {
                    if let Some(info_tools) = obj.get("info") {
                        let info = synthesize_agents(Some(info_tools), cached_hello_acp);
                        obj.insert("agentsInfo".into(), info);
                    }
                }
            }
            r
        }
        methods::SETTINGS_GET | methods::SETTINGS_SET => {
            if let Some(obj) = r.as_object_mut() {
                if !obj.contains_key("agents") || !obj["agents"].is_object() {
                    if let Some(tools) = obj.get("tools").cloned() {
                        obj.insert("agents".into(), tools);
                    }
                }
                if let Some(servers) = obj.get_mut("mcpServers").and_then(Value::as_array_mut) {
                    for srv in servers {
                        if let Some(so) = srv.as_object_mut() {
                            if !so.contains_key("agents") || !so["agents"].is_array() {
                                if let Some(tools) = so.get("tools").and_then(Value::as_array) {
                                    // Copy only valid `AgentId`s into `agents`, leaving bare legacy `"acp"` wildcard in `tools`.
                                    let valid_agents: Vec<Value> = tools
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .filter(|s| AgentId::try_new(*s).is_ok())
                                        .map(|s| Value::String(s.to_string()))
                                        .collect();
                                    if !valid_agents.is_empty() {
                                        so.insert("agents".into(), Value::Array(valid_agents));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            r
        }
        m if m.starts_with("session.") => {
            if r.get("tool").is_some() {
                ensure_agent_field(&mut r);
            }
            if let Some(info) = r.get_mut("info") {
                ensure_agent_field(info);
            }
            if let Some(sess) = r.get_mut("session") {
                ensure_agent_field(sess);
            }
            normalize_events_field(&mut r);
            r
        }
        _ => r,
    }
}

/// Keep legacy `hello["tools"]` and `hello["acpAgents"]` synchronized whenever `hello["agents"]`
/// is updated (e.g. after v2 `agents.detect`, `agents.updated`, `agents.updating`, or `agents.latest`),
/// so subsequent `hosts.list` snapshots never roll back newly detected or added agents.
pub fn sync_legacy_hello_fields_from_agents(hello: &mut Value) {
    let Some(agents) = hello.get("agents").and_then(Value::as_array).cloned() else {
        return;
    };
    let existing_tools = hello
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut next_acp = Vec::new();
    let mut next_tools = Vec::new();
    for a in &agents {
        let Some(id) = a.get("id").and_then(Value::as_str) else {
            continue;
        };
        let custom = a.get("custom").and_then(Value::as_bool).unwrap_or(false)
            || id.starts_with("acp:");
        if custom {
            let slug = id.strip_prefix("acp:").unwrap_or(id);
            let mut acp_obj = serde_json::Map::new();
            acp_obj.insert("id".into(), json!(slug));
            acp_obj.insert(
                "name".into(),
                json!(a.get("displayName").and_then(Value::as_str).unwrap_or(slug)),
            );
            acp_obj.insert(
                "enabled".into(),
                json!(a.get("enabled").and_then(Value::as_bool).unwrap_or(true)),
            );
            acp_obj.insert(
                "available".into(),
                json!(a.get("available").and_then(Value::as_bool).unwrap_or(false)),
            );
            for k in ["path", "version", "color", "loginHint"] {
                if let Some(v) = a.get(k).filter(|v| !v.is_null()) {
                    acp_obj.insert(k.into(), v.clone());
                }
            }
            next_acp.push(Value::Object(acp_obj));
        } else {
            let mut t_obj = serde_json::Map::new();
            t_obj.insert("kind".into(), json!(id));
            t_obj.insert(
                "available".into(),
                json!(a.get("available").and_then(Value::as_bool).unwrap_or(false)),
            );
            for k in [
                "path",
                "version",
                "oauthIsolation",
                "accountCount",
                "activeAccountId",
                "activeAccountLabel",
            ] {
                if let Some(v) = a.get(k).filter(|v| !v.is_null()) {
                    t_obj.insert(k.into(), v.clone());
                }
            }
            next_tools.push(Value::Object(t_obj));
        }
    }

    // Preserve legacy `"acp"` aggregate entry when custom ACP agents exist or previously existed.
    let had_acp_tool = existing_tools
        .iter()
        .any(|t| t.get("kind").and_then(Value::as_str) == Some("acp"));
    if !next_acp.is_empty() || had_acp_tool {
        let any_acp_avail = next_acp.iter().any(|a| {
            a.get("enabled").and_then(Value::as_bool).unwrap_or(false)
                && a.get("available").and_then(Value::as_bool).unwrap_or(false)
        });
        next_tools.push(json!({ "kind": "acp", "available": any_acp_avail }));
    }

    // Preserve non-AI workspace tool entries (`shell`, `files`, `browser`) from existing `hello.tools`.
    for t in existing_tools {
        if matches!(
            t.get("kind").and_then(Value::as_str),
            Some("shell" | "files" | "browser")
        ) {
            next_tools.push(t);
        }
    }

    if let Some(obj) = hello.as_object_mut() {
        obj.insert("tools".into(), Value::Array(next_tools));
        obj.insert("acpAgents".into(), Value::Array(next_acp));
    }
}

/// Normalize an incoming daemon notification into canonical v2 method + payload.
///
/// - For `acp.agentsUpdated` from a v1 daemon, `cached_hello_tools` is merged with the updated
///   `acpAgents` to produce the full v2 `agents.updated` `agents: Vec<AgentInfo>` payload.
/// - For `tools.updating` from a v1 daemon, `params["tools"]` (legacy `Vec<ToolInfo>`) is
///   synthesized into proper `Vec<AgentInfo>` merged with `cached_hello_acp` rather than copied raw.
pub fn normalize_notification(
    method: &str,
    mut params: Value,
    cached_hello_tools: Option<&Value>,
    cached_hello_acp: Option<&Value>,
) -> (String, Value) {
    match method {
        methods::EV_SESSION_UPDATED => {
            if let Some(info) = params.get_mut("info") {
                ensure_agent_field(info);
            }
            if let Some(sess) = params.get_mut("session") {
                ensure_agent_field(sess);
            }
            if params.get("tool").is_some() {
                ensure_agent_field(&mut params);
            }
            (method.to_string(), params)
        }
        methods::EV_SESSION_EVENT => {
            if let Some(ev) = params.get_mut("event") {
                normalize_event(ev);
            }
            (method.to_string(), params)
        }
        methods::EV_TOOLS_UPDATING | methods::EV_AGENTS_UPDATING => {
            ensure_agent_field(&mut params);
            if let Some(obj) = params.as_object_mut() {
                if !obj.get("agents").is_some_and(Value::is_array) {
                    if let Some(tools) = obj.get("tools").filter(|v| v.is_array()).cloned() {
                        let synthesized = synthesize_agents(Some(&tools), cached_hello_acp);
                        obj.insert("agents".into(), synthesized);
                    }
                }
            }
            (methods::EV_AGENTS_UPDATING.to_string(), params)
        }
        methods::EV_ACCOUNT_LOGIN | methods::EV_AGENTS_ACCOUNT_LOGIN => {
            ensure_agent_field(&mut params);
            (methods::EV_AGENTS_ACCOUNT_LOGIN.to_string(), params)
        }
        methods::EV_ACP_AGENTS_UPDATED => {
            let acp_agents = params.get("agents").cloned();
            let full_agents = synthesize_agents(cached_hello_tools, acp_agents.as_ref());
            let mut out = json!({ "agents": full_agents });
            if let Some(raw) = acp_agents {
                out["acpAgents"] = raw;
            }
            (methods::EV_AGENTS_UPDATED.to_string(), out)
        }
        _ => (method.to_string(), params),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesize_agents_merges_v1_tools_and_acp_agents_with_capabilities() {
        let tools = json!([
            {"kind": "claude", "available": true, "path": "/usr/bin/claude", "version": "2.1.0"},
            {"kind": "cursor", "available": true, "path": "/usr/bin/cursor-agent", "version": "1.0.0"},
            {"kind": "shell", "available": true},
            {"kind": "files", "available": true},
            {"kind": "browser", "available": true},
            {"kind": "acp", "available": false}
        ]);
        let acp_agents = json!([
            {"id": "copilot", "name": "GitHub Copilot", "enabled": true, "available": true, "path": "/usr/bin/copilot", "loginHint": "copilot login"}
        ]);
        let synthesized = synthesize_agents(Some(&tools), Some(&acp_agents));
        let arr = synthesized.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["id"], "claude");
        assert_eq!(arr[0]["capabilities"]["effort"], true);
        assert_eq!(arr[0]["capabilities"]["nativeFork"], true);
        assert_eq!(arr[1]["id"], "cursor");
        assert_eq!(arr[1]["capabilities"]["modelConfig"], true);
        assert_eq!(arr[2]["id"], "acp:copilot");
        assert_eq!(arr[2]["custom"], true);
        assert_eq!(arr[2]["displayName"], "GitHub Copilot");
        assert_eq!(arr[2]["capabilities"]["terminal"], false);
        assert_eq!(arr[2]["loginHint"], "copilot login");
    }

    #[test]
    fn downgrade_params_splits_custom_acp_and_mirrors_settings() {
        let p = downgrade_params(
            methods::SESSION_CREATE,
            json!({"agent": "acp:copilot", "cwd": "/tmp"}),
        );
        assert_eq!(p["tool"], "acp");
        assert_eq!(p["acpAgentId"], "copilot");

        let s = downgrade_params(
            methods::SETTINGS_SET,
            json!({
                "agents": {"claude": {"command": "/opt/claude"}, "acp:copilot": {"command": "/x"}},
                "tools": {"claude": {"command": "/old"}, "codex": {"command": "/deleted-override"}},
                "mcpServers": [{"name": "srv", "agents": ["claude", "acp:copilot"], "tools": ["claude", "codex"]}]
            }),
        );
        assert_eq!(s["tools"]["claude"]["command"], "/opt/claude");
        assert!(s["tools"].get("codex").is_none(), "deleted override must not be resurrected in tools");
        assert!(s["tools"].get("acp:copilot").is_none());
        // Specific custom ACP `"acp:copilot"` must NOT widen into legacy all-ACP wildcard `"acp"`,
        // while stale `"codex"` is removed to match the updated `agents` selection.
        assert_eq!(s["mcpServers"][0]["tools"], json!(["claude"]));

        // synthesize_agents must preserve v1 ToolInfo account status fields
        let synth = synthesize_agents(
            Some(&json!([{
                "kind": "qoder",
                "available": true,
                "path": "/bin/qodercli",
                "version": "1.2.0",
                "oauthIsolation": "isolated",
                "accountCount": 2,
                "activeAccountId": "acc-q1",
                "activeAccountLabel": "Qoder Pro"
            }])),
            None,
        );
        let q = &synth.as_array().unwrap()[0];
        assert_eq!(q["id"], "qoder");
        assert_eq!(q["oauthIsolation"], "isolated");
        assert_eq!(q["accountCount"], 2);
        assert_eq!(q["activeAccountId"], "acc-q1");
        assert_eq!(q["activeAccountLabel"], "Qoder Pro");
    }

    #[test]
    fn normalize_response_upgrades_v1_sessions_handoffs_stats_and_accounts() {
        let list = normalize_response(
            methods::SESSION_LIST,
            json!([
                {"id": "s1", "tool": "claude"},
                {"id": "s2", "tool": "acp", "acpAgentId": "copilot"}
            ]),
        );
        assert_eq!(list[0]["agent"], "claude");
        assert_eq!(list[1]["agent"], "acp:copilot");

        let sub = normalize_response(
            methods::SESSION_SUBSCRIBE,
            json!({
                "info": {"id": "s1", "tool": "acp", "acpAgentId": "copilot"},
                "events": [
                    {"seq": 1, "kind": "handoff", "direction": "to", "sessionId": "s2", "tool": "acp", "acpAgentId": "gemini"}
                ]
            }),
        );
        assert_eq!(sub["info"]["agent"], "acp:copilot");
        assert_eq!(sub["events"][0]["agent"], "acp:gemini");

        // Legacy/alternate nested "session" shape is also normalized.
        let sub_alt = normalize_response(
            methods::SESSION_SUBSCRIBE,
            json!({
                "session": {"id": "s1", "tool": "acp", "acpAgentId": "copilot"},
                "events": []
            }),
        );
        assert_eq!(sub_alt["session"]["agent"], "acp:copilot");

        // Generic `session.*` fallback normalizes nested `info` too.
        let generic_info = normalize_response(
            "session.customSnapshot",
            json!({
                "info": {"id": "s1", "tool": "acp", "acpAgentId": "copilot"}
            }),
        );
        assert_eq!(generic_info["info"]["agent"], "acp:copilot");

        let stats = normalize_response(
            methods::STATS_USAGE,
            json!({
                "daily": [{"day": "2026-12-14", "tool": "claude", "usage": {}}],
                "summary": {"topModelTool": "claude"}
            }),
        );
        assert_eq!(stats["daily"][0]["agent"], "claude");
        assert_eq!(stats["summary"]["topModelAgent"], "claude");

        let accounts = normalize_response(
            methods::AGENTS_ACCOUNTS_LIST,
            json!({
                "tools": [{"tool": "codex", "accounts": [{"id": "a1", "tool": "codex"}]}]
            }),
        );
        assert_eq!(accounts["agents"][0]["agent"], "codex");
        assert_eq!(accounts["agents"][0]["accounts"][0]["agent"], "codex");
        assert_eq!(accounts["agents"][0]["authSchema"]["supportsConvert"], true);
    }

    #[test]
    fn normalize_notification_rewrites_v1_events_and_merges_acp_agents_updated() {
        let cached_tools = json!([
            {"kind": "claude", "available": true, "path": "/bin/claude"}
        ]);
        let (m, p) = normalize_notification(
            methods::EV_ACP_AGENTS_UPDATED,
            json!({"agents": [{"id": "copilot", "name": "Copilot", "enabled": true, "available": true}]}),
            Some(&cached_tools),
            None,
        );
        assert_eq!(m, methods::EV_AGENTS_UPDATED);
        let arr = p["agents"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], "claude");
        assert_eq!(arr[1]["id"], "acp:copilot");

        let cached_acp = json!([
            {"id": "copilot", "name": "Copilot", "enabled": true, "available": true}
        ]);
        let (m2, p2) = normalize_notification(
            methods::EV_TOOLS_UPDATING,
            json!({
                "tool": "claude",
                "running": false,
                "tools": [{"kind": "claude", "available": true, "version": "2.2.0"}]
            }),
            None,
            Some(&cached_acp),
        );
        assert_eq!(m2, methods::EV_AGENTS_UPDATING);
        assert_eq!(p2["agent"], "claude");
        let upd_agents = p2["agents"].as_array().unwrap();
        assert_eq!(upd_agents.len(), 2);
        assert_eq!(upd_agents[0]["id"], "claude");
        assert_eq!(upd_agents[0]["version"], "2.2.0");
        assert!(upd_agents[0]["capabilities"].is_object());
        assert_eq!(upd_agents[1]["id"], "acp:copilot");

        let (m3, p3) = normalize_notification(
            methods::EV_SESSION_EVENT,
            json!({"sessionId": "s1", "event": {"seq": 5, "kind": "handoff", "tool": "acp", "acpAgentId": "copilot"}}),
            None,
            None,
        );
        assert_eq!(m3, methods::EV_SESSION_EVENT);
        assert_eq!(p3["event"]["agent"], "acp:copilot");
    }

    #[test]
    fn mcp_settings_v1_roundtrip_preserves_all_to_single_and_acp_wildcard() {
        // 1. Legacy v1 settings with `tools: ["acp"]` wildcard must NOT inject invalid `"acp"` into `agents`
        let norm_wildcard = normalize_response(
            methods::SETTINGS_GET,
            json!({
                "tools": {},
                "mcpServers": [
                    {"name": "s_acp", "enabled": true, "transport": "stdio", "command": "npx", "tools": ["acp"]},
                    {"name": "s_all", "enabled": true, "transport": "stdio", "command": "npx", "tools": []},
                    {"name": "s_mix", "enabled": true, "transport": "stdio", "command": "npx", "tools": ["claude", "acp"]}
                ]
            }),
        );
        // Must deserialize cleanly as v2 DaemonSettings (no bare `"acp"` in `agents: Vec<AgentId>`)
        let parsed: yi_proto::DaemonSettings = serde_json::from_value(norm_wildcard.clone()).unwrap();
        assert!(parsed.mcp_servers[0].agents.is_empty());
        assert_eq!(parsed.mcp_servers[0].tools, vec![yi_proto::ToolKind::Acp]);
        assert!(!parsed.mcp_servers[0].matches_agent(&AgentId::builtin("claude")));
        assert!(parsed.mcp_servers[0].matches_agent(&AgentId::custom_acp("copilot").unwrap()));
        assert_eq!(parsed.mcp_servers[2].agents, vec![AgentId::builtin("claude")]);
        assert_eq!(parsed.mcp_servers[2].tools, vec![yi_proto::ToolKind::Claude, yi_proto::ToolKind::Acp]);

        // 2. Switching an MCP server from All (`tools: []`) to Codex-only on a v1 host must NOT revert to empty `tools`
        let saved_v1_editor = downgrade_params(
            methods::SETTINGS_SET,
            json!({
                "tools": {},
                "agents": {},
                "mcpServers": [
                    {"name": "s_all", "enabled": true, "transport": "stdio", "command": "npx", "agents": [], "tools": ["codex"]}
                ]
            }),
        );
        assert_eq!(saved_v1_editor["mcpServers"][0]["tools"], json!(["codex"]));

        // 3. Synchronized v2 edit (`agents: ["codex"], tools: ["codex"]`) also downgrades to `tools: ["codex"]`
        let saved_v2_editor = downgrade_params(
            methods::SETTINGS_SET,
            json!({
                "tools": {},
                "agents": {},
                "mcpServers": [
                    {"name": "s_all", "enabled": true, "transport": "stdio", "command": "npx", "agents": ["codex"], "tools": ["codex"]}
                ]
            }),
        );
        assert_eq!(saved_v2_editor["mcpServers"][0]["tools"], json!(["codex"]));

        // 4. `tools.latest` on v1 host preserves cached custom ACP agents in `agentsInfo`
        let cached_acp = json!([
            {"id": "copilot", "name": "Copilot", "enabled": true, "available": true}
        ]);
        let latest = normalize_response_with_context(
            methods::AGENTS_LATEST,
            json!({
                "tools": {"claude": {"latest": "2.3.0"}},
                "info": [{"kind": "claude", "available": true, "version": "2.2.0"}]
            }),
            Some(&cached_acp),
        );
        let latest_agents = latest["agentsInfo"].as_array().unwrap();
        assert_eq!(latest_agents.len(), 2);
        assert_eq!(latest_agents[0]["id"], "claude");
        assert_eq!(latest_agents[1]["id"], "acp:copilot");

        // 5. `sync_legacy_hello_fields_from_agents` keeps `tools` and `acpAgents` aligned with v2 `agents`
        let mut hello = json!({
            "tools": [
                {"kind": "claude", "available": false},
                {"kind": "shell", "available": true},
                {"kind": "files", "available": true}
            ],
            "acpAgents": [],
            "agents": [
                {"id": "claude", "displayName": "Claude Code", "custom": false, "enabled": true, "available": true, "version": "2.3.0", "accountCount": 2},
                {"id": "acp:copilot", "displayName": "Copilot", "custom": true, "enabled": true, "available": true, "path": "/usr/bin/copilot"}
            ]
        });
        sync_legacy_hello_fields_from_agents(&mut hello);
        assert_eq!(hello["acpAgents"].as_array().unwrap().len(), 1);
        assert_eq!(hello["acpAgents"][0]["id"], "copilot");
        let tools_arr = hello["tools"].as_array().unwrap();
        assert!(tools_arr.iter().any(|t| t["kind"] == "claude" && t["available"] == true && t["accountCount"] == 2));
        assert!(tools_arr.iter().any(|t| t["kind"] == "acp" && t["available"] == true));
        assert!(tools_arr.iter().any(|t| t["kind"] == "shell" && t["available"] == true));
    }

    #[test]
    fn v1_compat_rejects_specific_acp_mcp_and_converts_history_list_and_batch_import() {
        // [ri2-0] Specific custom ACP MCP selection cannot be faithfully represented on v1 daemons
        let specific_acp_settings = json!({
            "mcpServers": [
                {"name": "only_foo", "enabled": true, "transport": "stdio", "command": "npx", "agents": ["acp:foo"], "tools": []}
            ]
        });
        let err = validate_v1_downgrade(methods::SETTINGS_SET, &specific_acp_settings).unwrap_err();
        assert_eq!(
            err.detail.as_ref().map(|d| d.key.as_str()),
            Some("mcp.specificAcpRequiresV2Daemon")
        );

        // Built-ins + explicit `"acp"` wildcard pass v1 validation
        let wildcard_settings = json!({
            "mcpServers": [
                {"name": "wild", "enabled": true, "transport": "stdio", "command": "npx", "agents": ["claude"], "tools": ["claude", "acp"]}
            ]
        });
        assert!(validate_v1_downgrade(methods::SETTINGS_SET, &wildcard_settings).is_ok());

        // `downgrade_params` never synthesizes `"acp"` wildcard from specific `"acp:foo"`
        let downgraded_mcp = downgrade_params(
            methods::SETTINGS_SET,
            json!({
                "mcpServers": [
                    {"name": "mix", "enabled": true, "transport": "stdio", "command": "npx", "agents": ["claude", "acp:foo"], "tools": ["claude"]}
                ]
            }),
        );
        assert_eq!(downgraded_mcp["mcpServers"][0]["tools"], json!(["claude"]));

        // [ri2-7] `history.import` batch items convert `agent` -> `tool` (+ optional `acpAgentId`)
        let downgraded_import = downgrade_params(
            methods::HISTORY_IMPORT,
            json!({
                "items": [
                    {"agent": "claude", "id": "ext-1", "cwd": "/repo"},
                    {"agent": "acp:copilot", "id": "ext-2", "cwd": "/repo"}
                ],
                "launch": false
            }),
        );
        assert_eq!(downgraded_import["items"][0]["tool"], "claude");
        assert_eq!(downgraded_import["items"][1]["tool"], "acp");
        assert_eq!(downgraded_import["items"][1]["acpAgentId"], "copilot");

        // [ri2-7] `history.list` envelope `{ entries: [...] }` populates canonical `agent` on every entry
        let norm_hist = normalize_response(
            methods::HISTORY_LIST,
            json!({
                "entries": [
                    {"tool": "claude", "id": "c1", "cwd": "/a", "title": "T1"},
                    {"tool": "codex", "id": "x1", "cwd": "/b", "title": "T2"}
                ],
                "noiseCount": 0,
                "fromCache": true,
                "syncing": false,
                "truncated": false,
                "elapsedMs": 1
            }),
        );
        assert_eq!(norm_hist["entries"][0]["agent"], "claude");
        assert_eq!(norm_hist["entries"][1]["agent"], "codex");

        // [ri-19][ri1-1] v1 synthesized terminal perms match real Cursor & OpenCode capabilities
        let cursor_caps = builtin_capabilities("cursor");
        assert_eq!(cursor_caps.permission_modes.terminal, vec!["default", "plan", "bypass"]);
        let oc_caps = builtin_capabilities("opencode");
        assert_eq!(oc_caps.permission_modes.terminal, vec!["default", "bypass"]);

        // [ri-19] Provider login responses normalize `agent` inside nested `logins` arrays
        let norm_prov = normalize_response(
            methods::AGENTS_ACCOUNTS_PROVIDERS_LIST,
            json!({
                "tool": "opencode",
                "logins": [{"jobId": "j1", "tool": "opencode", "providerId": "openai"}],
                "summary": {
                    "tool": "opencode",
                    "logins": [{"jobId": "j2", "tool": "opencode", "providerId": "anthropic"}]
                }
            }),
        );
        assert_eq!(norm_prov["agent"], "opencode");
        assert_eq!(norm_prov["logins"][0]["agent"], "opencode");
        assert_eq!(norm_prov["summary"]["logins"][0]["agent"], "opencode");
    }

    #[test]
    fn normalize_response_for_proto_skips_v2_event_scan_and_upgrades_v1() {
        let payload = json!({
            "info": {"id": "s1", "tool": "claude"},
            "events": [{"seq": 1, "ts": 10, "kind": "handoff", "sessionId": "s2", "tool": "codex", "to": true}]
        });
        let v2 = normalize_response_for_proto(methods::SESSION_SUBSCRIBE, payload.clone(), 2, None);
        assert!(v2["events"][0].get("agent").is_none(), "v2 skips per-event normalization");
        let v1 = normalize_response_for_proto(methods::SESSION_SUBSCRIBE, payload, 1, None);
        assert_eq!(v1["info"]["agent"], "claude");
        assert_eq!(v1["events"][0]["agent"], "codex");
    }

    #[test]
    fn downgrade_and_canonical_are_bijective() {
        let v1_methods = [
            methods::TOOLS_DETECT,
            methods::ACP_TEST,
            methods::TOOLS_MODELS,
            methods::TOOLS_MODEL_CONFIG,
            methods::TOOLS_QUOTA,
            methods::TOOLS_QUOTAS,
            methods::TOOLS_LATEST,
            methods::TOOLS_UPDATE,
            methods::TOOLS_ACCOUNTS_LIST,
            methods::TOOLS_ACCOUNTS_CAPTURE,
            methods::TOOLS_ACCOUNTS_SAVE,
            methods::TOOLS_ACCOUNTS_DELETE,
            methods::TOOLS_ACCOUNTS_ACTIVATE,
            methods::TOOLS_ACCOUNTS_SET_POLICY,
            methods::TOOLS_ACCOUNTS_LOGIN_START,
            methods::TOOLS_ACCOUNTS_LOGIN_INPUT,
            methods::TOOLS_ACCOUNTS_LOGIN_CANCEL,
            methods::TOOLS_ACCOUNTS_EXPORT,
            methods::TOOLS_ACCOUNTS_REVEAL,
            methods::TOOLS_ACCOUNTS_IMPORT,
            methods::TOOLS_ACCOUNTS_CONVERT,
            methods::TOOLS_ACCOUNTS_REORDER,
            methods::TOOLS_ACCOUNTS_TEST,
            methods::TOOLS_ACCOUNTS_PROVIDERS_LIST,
            methods::TOOLS_ACCOUNTS_PROVIDERS_SAVE_KEY,
            methods::TOOLS_ACCOUNTS_PROVIDERS_SWITCH,
            methods::TOOLS_ACCOUNTS_PROVIDERS_REMOVE,
            methods::TOOLS_ACCOUNTS_PROVIDERS_EXPORT,
            methods::TOOLS_ACCOUNTS_PROVIDERS_IMPORT,
            methods::TOOLS_ACCOUNTS_PROVIDERS_LOGIN_START,
            methods::TOOLS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL,
        ];
        for v1 in v1_methods {
            let v2 = methods::canonical_agent_method(v1);
            assert_ne!(v2, v1, "expected canonical v2 method for {v1}");
            assert_eq!(
                downgrade_method(v2),
                v1,
                "downgrade_method({v2}) must invert canonical_agent_method({v1})"
            );
            assert_eq!(methods::canonical_agent_method(v2), v2);
            assert_eq!(downgrade_method(v1), v1);
        }
        assert_eq!(downgrade_method("agents.custom.list"), "agents.custom.list");
        assert_eq!(methods::canonical_agent_method(methods::ACP_AGENTS), methods::ACP_AGENTS);
    }

    #[test]
    fn normalize_response_upgrades_quota_search_and_review() {
        let quota = normalize_response(
            methods::AGENTS_QUOTA,
            json!({"tool": "claude", "windows": [], "fetchedAt": 1}),
        );
        assert_eq!(quota["agent"], "claude");

        let quota_v1 = normalize_response(
            methods::TOOLS_QUOTA,
            json!({"tool": "codex", "windows": [], "fetchedAt": 1}),
        );
        assert_eq!(quota_v1["agent"], "codex");

        let hits = normalize_response(
            methods::SEARCH_MESSAGES,
            json!([
                {"sessionId": "s1", "seq": 1, "ts": 10, "kind": "user", "title": "A", "tool": "claude", "cwd": "/repo", "snippet": "hi"},
                {"sessionId": "s2", "seq": 2, "ts": 20, "kind": "assistant", "title": "B", "tool": "acp", "acpAgentId": "demo", "cwd": "/repo", "snippet": "yo"}
            ]),
        );
        assert_eq!(hits[0]["agent"], "claude");
        assert_eq!(hits[1]["agent"], "acp:demo");

        let findings = normalize_response(
            methods::REVIEW_FINDINGS_GET,
            json!({"sessionId": "r1", "status": "idle", "tool": "codex", "round": 1}),
        );
        assert_eq!(findings["agent"], "codex");

        let started = normalize_response(
            methods::REVIEW_START,
            json!({
                "session": {"id": "r2", "tool": "acp", "acpAgentId": "reviewer"},
                "reviewMeta": {"scope": "working"}
            }),
        );
        assert_eq!(started["session"]["agent"], "acp:reviewer");
    }
}
