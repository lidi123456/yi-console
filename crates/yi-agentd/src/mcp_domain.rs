//! Generic 2-tool progressive-disclosure MCP domain registry:
//! - Single-domain (`DomainSpec`): `<domain>_guide` + `<domain>_call`
//! - Multi-domain (`MultiDomainSpec`): `yi_guide(domain?, action?)` + `yi_call(action="<domain>.<action>", args?)`

use crate::mcp::{tool_error, tool_ok};
use serde_json::{json, Map, Value};
use yi_proto::ExternalMcpTier;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionAccess {
    /// L0: Allowed everywhere including read-only review and plan modes
    ReadOnly,
    /// L0-collab: Worker-to-Coordinator collaboration signal (`collab.report` / `collab.ask`),
    /// always allowed for Workers even in read-only / plan mode
    CollabSignal,
    /// L1a: Mutates only the caller's own session metadata (allowed in plan mode, denied in read-only review)
    SelfMetaWrite,
    /// L1b: Scoped write within current session/project (denied in plan mode and read-only review)
    ScopedWrite,
    /// L2: Cross-boundary or high-impact write (requires user confirmation card unless autonomous; denied in plan/review)
    Confirm,
}

impl ActionAccess {
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::CollabSignal => "collab-signal",
            Self::SelfMetaWrite => "self-meta",
            Self::ScopedWrite => "scoped-write",
            Self::Confirm => "confirm",
        }
    }
}

/// External standalone MCP (`yi-agentd mcp`) exposure policy declared per action.
/// Keeps external tier and anchor requirements co-located with `ActionDef` as a single source of truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalPolicy {
    /// Not exposed to standalone external MCP clients (e.g. review-sidecar-only actions)
    InternalOnly,
    /// Exposed to external MCP clients at or above `min_tier`
    Allow(ExternalMcpTier),
    /// Exposed to external MCP clients at or above `min_tier`, requiring a bound `--session` anchor
    RequireAnchor(ExternalMcpTier),
}

/// Session roles permitted to discover and call an action.
/// Serves as the single source of truth shared by `yi_guide` filtering and `yi_call` enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionRoles(u8);

impl ActionRoles {
    /// Ordinary top-level structured host session (`!bot && !side_chat && !review`)
    pub const MAIN: Self = Self(1 << 0);
    /// Normal side chat (`!bot && side_chat && !review`)
    pub const SIDE: Self = Self(1 << 1);
    /// AI code review side chat (`!bot && review.is_some()`)
    pub const REVIEW: Self = Self(1 << 2);
    /// Bot or Bot-task session (`bot.is_some()`)
    pub const BOT: Self = Self(1 << 3);
    /// Multi-agent collaboration Worker sidecar (`collab.is_some()`)
    pub const WORKER: Self = Self(1 << 4);

    pub const MAIN_AND_SIDE: Self = Self(Self::MAIN.0 | Self::SIDE.0);
    pub const NON_BOT: Self = Self(Self::MAIN.0 | Self::SIDE.0 | Self::REVIEW.0 | Self::WORKER.0);
    pub const ALL: Self = Self(Self::MAIN.0 | Self::SIDE.0 | Self::REVIEW.0 | Self::BOT.0 | Self::WORKER.0);

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

#[derive(Debug)]
pub struct ActionDef {
    pub name: &'static str,
    pub access: ActionAccess,
    pub roles: ActionRoles,
    pub external: ExternalPolicy,
    pub summary: &'static str,
    pub notes: &'static str,
    pub input_schema: fn() -> Value,
    pub example: fn() -> Value,
}

pub struct DomainSpec {
    pub domain: &'static str,
    pub guide_tool: &'static str,
    pub call_tool: &'static str,
    pub guide_desc: &'static str,
    pub call_desc: &'static str,
    pub actions: &'static [ActionDef],
}

pub struct DomainEntry {
    pub name: &'static str,
    pub summary: &'static str,
    pub actions: &'static [ActionDef],
}

/// Declarative top-level MCP tool promoted from a `<domain>.<action>` for zero-hop invocation.
pub struct PromotedToolEntry {
    pub name: &'static str,
    pub domain: &'static str,
    pub action: &'static str,
    /// Optional companion action `(domain, action)` that must also be eligible to expose this tool
    /// (e.g. `wait_subagent` is promoted only for callers that can also `collab.spawn`).
    pub gate: Option<(&'static str, &'static str)>,
    pub description: &'static str,
    pub input_schema: fn() -> Value,
}

pub struct MultiDomainSpec {
    pub server: &'static str,
    pub guide_tool: &'static str,
    pub call_tool: &'static str,
    pub guide_desc: &'static str,
    pub call_desc: &'static str,
    pub domains: &'static [DomainEntry],
    pub promoted: &'static [PromotedToolEntry],
}

impl DomainSpec {
    /// Returns the exact two-tool MCP surface (`<domain>_guide` + `<domain>_call`).
    pub fn tool_schemas(&self) -> Vec<Value> {
        vec![
            json!({
                "name": self.guide_tool,
                "description": self.guide_desc,
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "description": "Optional action name to inspect its full args schema and examples, or \"all\" for every allowed action. Omit to list available actions and current context."
                        }
                    }
                }
            }),
            json!({
                "name": self.call_tool,
                "description": self.call_desc,
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": false,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "description": "Action name to execute (call the guide tool if unsure)."
                        },
                        "args": {
                            "type": "object",
                            "description": "Arguments object matching the action's inputSchema (omit or {} when no parameters are needed)."
                        }
                    },
                    "required": ["action"]
                }
            }),
        ]
    }

    /// Render the progressive-disclosure guide directory, `"all"` dump, or single-action schema.
    pub fn render_guide(
        &self,
        requested_action: Option<&str>,
        allow: impl Fn(&ActionDef) -> bool,
        context: Value,
    ) -> Value {
        let allowed: Vec<&ActionDef> = self.actions.iter().filter(|a| allow(a)).collect();
        let req = requested_action.map(str::trim).filter(|s| !s.is_empty());

        let Some(req) = req else {
            let mut text = format!("Domain `{}` — available actions:\n", self.domain);
            for a in &allowed {
                text.push_str(&format!("- `{}` [{}]: {}\n", a.name, a.access.label(), a.summary));
            }
            if !context.is_null() {
                text.push_str("\nCurrent context:\n");
                text.push_str(&serde_json::to_string_pretty(&context).unwrap_or_default());
                text.push('\n');
            }
            text.push_str(&format!(
                "\nCall `{}` with `{{\"action\":\"<name>\"}}` for the full args schema, or `{}` with `{{\"action\":\"<name>\",\"args\":{{...}}}}` to execute.",
                self.guide_tool, self.call_tool
            ));
            let rows: Vec<Value> = allowed
                .iter()
                .map(|a| {
                    json!({
                        "name": a.name,
                        "access": a.access.label(),
                        "summary": a.summary,
                    })
                })
                .collect();
            return tool_ok(
                &text,
                json!({
                    "domain": self.domain,
                    "context": context,
                    "actions": rows,
                }),
            );
        };

        if req == "all" {
            let mut text = format!("Domain `{}` — all allowed actions:\n", self.domain);
            let mut rows = Vec::with_capacity(allowed.len());
            for a in &allowed {
                let schema = (a.input_schema)();
                let example = (a.example)();
                text.push_str(&format!(
                    "\n## `{}` [{}]\n{}\nRules: {}\nSchema: {}\nExample: {}\n",
                    a.name,
                    a.access.label(),
                    a.summary,
                    a.notes,
                    serde_json::to_string(&schema).unwrap_or_default(),
                    serde_json::to_string(&json!({"action": a.name, "args": example})).unwrap_or_default(),
                ));
                rows.push(json!({
                    "name": a.name,
                    "access": a.access.label(),
                    "summary": a.summary,
                    "notes": a.notes,
                    "inputSchema": schema,
                    "example": example,
                }));
            }
            return tool_ok(
                &text,
                json!({
                    "domain": self.domain,
                    "context": context,
                    "actions": rows,
                }),
            );
        }

        let Some(action) = self.actions.iter().find(|a| a.name == req && allow(a)) else {
            let avail: Vec<&str> = allowed.iter().map(|a| a.name).collect();
            return tool_error(&format!(
                "Unknown or unavailable action `{req}` for `{}`. Available actions: {}",
                self.domain,
                if avail.is_empty() {
                    "(none)".to_string()
                } else {
                    avail.join(", ")
                }
            ));
        };

        let schema = (action.input_schema)();
        let example = (action.example)();
        let text = format!(
            "Action `{}` ({}) [{}]\n{}\n\nRules: {}\n\nargs schema:\n{}\n\nCall `{}` with:\n{}",
            action.name,
            self.domain,
            action.access.label(),
            action.summary,
            action.notes,
            serde_json::to_string_pretty(&schema).unwrap_or_default(),
            self.call_tool,
            serde_json::to_string_pretty(&json!({"action": action.name, "args": example})).unwrap_or_default(),
        );
        tool_ok(
            &text,
            json!({
                "domain": self.domain,
                "action": action.name,
                "access": action.access.label(),
                "summary": action.summary,
                "notes": action.notes,
                "inputSchema": schema,
                "example": example,
                "context": context,
            }),
        )
    }

    /// Parse and validate `<domain>_call` arguments, emitting self-correcting errors on unknown/disallowed actions or invalid `args`.
    pub fn parse_call(
        &self,
        raw_args: &Value,
        allow: impl Fn(&ActionDef) -> Result<(), String>,
    ) -> Result<(&'static ActionDef, Value), Value> {
        let avail: Vec<&str> = self
            .actions
            .iter()
            .filter(|a| allow(a).is_ok())
            .map(|a| a.name)
            .collect();
        let avail_str = if avail.is_empty() {
            "(none)".to_string()
        } else {
            avail.join(", ")
        };

        let Some(action_name) = raw_args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(tool_error(&format!(
                "Missing required `action` for `{}`. Available actions: {avail_str}. Call `{}` for schemas.",
                self.call_tool, self.guide_tool
            )));
        };

        let Some(action) = self.actions.iter().find(|a| a.name == action_name) else {
            return Err(tool_error(&format!(
                "Unknown action `{action_name}` for `{}`. Available actions: {avail_str}. Call `{}` for schemas.",
                self.call_tool, self.guide_tool
            )));
        };

        if let Err(reason) = allow(action) {
            return Err(tool_error(&reason));
        }

        let inner = extract_inner_args(raw_args, action, None)?;
        Ok((action, inner))
    }
}

impl MultiDomainSpec {
    /// Returns the exact two-tool MCP surface (`yi_guide` + `yi_call`).
    pub fn tool_schemas(&self) -> Vec<Value> {
        self.tool_schemas_with_descs(
            self.guide_desc,
            self.call_desc,
            &["collab", "session", "review", "worktree", "memory"],
            &["collab.spawn", "memory.read", "session.rename", "review.start", "worktree.enter"],
        )
    }

    /// Returns the two-tool MCP surface with caller-scoped tool descriptions and parameter examples.
    pub fn tool_schemas_with_descs(
        &self,
        guide_desc: &str,
        call_desc: &str,
        domain_examples: &[&str],
        action_examples: &[&str],
    ) -> Vec<Value> {
        let dom_ex = if domain_examples.is_empty() {
            String::new()
        } else {
            format!(
                " (e.g. {})",
                domain_examples
                    .iter()
                    .map(|d| format!("\"{d}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let guide_act_ex = if action_examples.is_empty() {
            String::new()
        } else {
            format!(
                " (e.g. {})",
                action_examples
                    .iter()
                    .take(3)
                    .map(|a| format!("\"{a}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let call_act_ex = if action_examples.is_empty() {
            String::new()
        } else {
            format!(
                " (e.g. {})",
                action_examples
                    .iter()
                    .map(|a| format!("\"{a}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        vec![
            json!({
                "name": self.guide_tool,
                "description": guide_desc,
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "domain": {
                            "type": "string",
                            "description": format!("Optional domain name{dom_ex} to list its available actions, or \"all\" for a summary of all domains.")
                        },
                        "action": {
                            "type": "string",
                            "description": format!("Optional fully-qualified action name{guide_act_ex} or action name within `domain` (or \"all\" with `domain`) to inspect full inputSchema and examples.")
                        }
                    }
                }
            }),
            json!({
                "name": self.call_tool,
                "description": call_desc,
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": false,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "description": format!("Fully-qualified action name `<domain>.<action>`{call_act_ex}. Call `{}` if unsure.", self.guide_tool)
                        },
                        "args": {
                            "type": "object",
                            "description": "Arguments object matching the action's inputSchema (omit or {} when no parameters are needed)."
                        }
                    },
                    "required": ["action"]
                }
            }),
        ]
    }

    /// Returns all known MCP tool names exposed by this spec (`guide_tool`, `call_tool`, and any
    /// declaratively promoted top-level shortcuts). Single source of truth for allowlists & gateway matching.
    pub fn all_tool_names(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.guide_tool)
            .chain(std::iter::once(self.call_tool))
            .chain(self.promoted.iter().map(|p| p.name))
    }

    /// Look up a declaratively promoted top-level tool by its MCP tool name.
    pub fn find_promoted_tool(&self, tool: &str) -> Option<&'static PromotedToolEntry> {
        self.promoted.iter().find(|p| p.name == tool)
    }

    /// Returns the caller-scoped two-tool MCP surface plus eligible promoted top-level tools.
    pub fn tool_schemas_with_promoted(
        &self,
        guide_desc: &str,
        call_desc: &str,
        domain_examples: &[&str],
        action_examples: &[&str],
        allow_promoted: impl Fn(&str, &ActionDef) -> bool,
    ) -> Vec<Value> {
        let mut out = self.tool_schemas_with_descs(guide_desc, call_desc, domain_examples, action_examples);
        for p in self.promoted {
            let Some((dom, act)) = self.find_action(Some(p.domain), p.action) else {
                continue;
            };
            if !allow_promoted(dom.name, act) {
                continue;
            }
            if let Some((gd, ga)) = p.gate {
                let Some((gdom, gact)) = self.find_action(Some(gd), ga) else {
                    continue;
                };
                if !allow_promoted(gdom.name, gact) {
                    continue;
                }
            }
            let ro = act.access == ActionAccess::ReadOnly;
            let destructive = act.access == ActionAccess::Confirm
                && matches!(act.name, "remove" | "prune" | "delete");
            out.push(json!({
                "name": p.name,
                "description": p.description,
                "annotations": {
                    "readOnlyHint": ro,
                    "destructiveHint": destructive,
                    "idempotentHint": ro,
                    "openWorldHint": false
                },
                "inputSchema": (p.input_schema)(),
            }));
        }
        out
    }

    /// Returns the caller-scoped two-tool MCP surface plus optional flat tools (`<domain>__<action>`)
    /// for external clients configured with `--flat-tools` (omits promoted shortcuts to avoid duplicates).
    pub fn flat_tool_schemas_with_descs(
        &self,
        guide_desc: &str,
        call_desc: &str,
        domain_examples: &[&str],
        action_examples: &[&str],
        allow: impl Fn(&str, &ActionDef) -> bool,
    ) -> Vec<Value> {
        let mut out = self.tool_schemas_with_descs(guide_desc, call_desc, domain_examples, action_examples);
        for dom in self.domains {
            for act in dom.actions {
                if !allow(dom.name, act) {
                    continue;
                }
                let flat_name = format!("{}__{}", dom.name, act.name);
                let ro = act.access == ActionAccess::ReadOnly;
                let destructive = act.access == ActionAccess::Confirm
                    && matches!(act.name, "remove" | "prune" | "delete");
                out.push(json!({
                    "name": flat_name,
                    "description": format!("[{}.{} | {}] {}", dom.name, act.name, act.access.label(), act.summary),
                    "annotations": {
                        "readOnlyHint": ro,
                        "destructiveHint": destructive,
                        "idempotentHint": ro,
                        "openWorldHint": false
                    },
                    "inputSchema": (act.input_schema)(),
                }));
            }
        }
        out
    }

    /// Resolve a flat tool name (`<domain>__<action>`) back to `"<domain>.<action>"`.
    pub fn resolve_flat_tool(&self, tool: &str) -> Option<String> {
        let (d, a) = tool.split_once("__")?;
        let (dom, act) = self.find_action(Some(d), a)?;
        Some(format!("{}.{}", dom.name, act.name))
    }

    /// Resolve a domain + action pair from `("domain.action")` or `(Some("domain"), "action")`.
    pub fn find_action(&self, domain_opt: Option<&str>, raw_action: &str) -> Option<(&'static DomainEntry, &'static ActionDef)> {
        let trimmed = raw_action.trim();
        if let Some((d, a)) = trimmed.split_once('.') {
            let dom = self.domains.iter().find(|x| x.name == d.trim())?;
            let act = dom.actions.iter().find(|x| x.name == a.trim())?;
            return Some((dom, act));
        }
        if let Some(d) = domain_opt.map(str::trim).filter(|s| !s.is_empty()) {
            let dom = self.domains.iter().find(|x| x.name == d)?;
            let act = dom.actions.iter().find(|x| x.name == trimmed)?;
            return Some((dom, act));
        }
        // Unambiguous bare action lookup
        let mut matches = Vec::new();
        for dom in self.domains {
            if let Some(act) = dom.actions.iter().find(|x| x.name == trimmed) {
                matches.push((dom, act));
            }
        }
        if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        }
    }

    /// 2-level progressive-disclosure guide:
    /// 1) No args -> available domains + allowed action names + live context
    /// 2) `domain="<d>"` -> actions in domain `<d>` with summaries & access tags
    /// 3) `action="<d>.<a>"` (or `domain="<d>", action="<a>"`) -> full inputSchema, rules & example
    pub fn render_guide(
        &self,
        domain_opt: Option<&str>,
        action_opt: Option<&str>,
        allow: impl Fn(&str, &ActionDef) -> bool,
        context: Value,
    ) -> Value {
        let dom_req = domain_opt.map(str::trim).filter(|s| !s.is_empty());
        let act_req = action_opt.map(str::trim).filter(|s| !s.is_empty());

        // Case A: specific action requested (or `action="all"` with a domain)
        if let Some(req_act) = act_req {
            if req_act == "all" {
                if let Some(d_name) = dom_req.filter(|d| *d != "all") {
                    let Some(dom) = self.domains.iter().find(|d| d.name == d_name) else {
                        return self.unknown_domain_err(d_name, &allow);
                    };
                    let allowed: Vec<&ActionDef> = dom.actions.iter().filter(|a| allow(dom.name, a)).collect();
                    if allowed.is_empty() {
                        return tool_error(&format!("Domain `{d_name}` has no available actions in this session."));
                    }
                    let mut text = format!("Domain `{}` — all allowed actions:\n", dom.name);
                    let mut rows = Vec::with_capacity(allowed.len());
                    for a in &allowed {
                        let fq = format!("{}.{}", dom.name, a.name);
                        let schema = (a.input_schema)();
                        let example = (a.example)();
                        text.push_str(&format!(
                            "\n## `{fq}` [{}]\n{}\nRules: {}\nSchema: {}\nExample: {}\n",
                            a.access.label(),
                            a.summary,
                            a.notes,
                            serde_json::to_string(&schema).unwrap_or_default(),
                            serde_json::to_string(&json!({"action": fq, "args": example})).unwrap_or_default(),
                        ));
                        rows.push(json!({
                            "action": fq,
                            "domain": dom.name,
                            "name": a.name,
                            "access": a.access.label(),
                            "summary": a.summary,
                            "notes": a.notes,
                            "inputSchema": schema,
                            "example": example,
                        }));
                    }
                    return tool_ok(&text, json!({"server": self.server, "domain": dom.name, "context": context, "actions": rows}));
                }
            } else {
                let Some((dom, act)) = self.find_action(dom_req, req_act) else {
                    let avail = self.available_fq_actions(&allow);
                    return tool_error(&format!(
                        "Unknown action `{req_act}` for `{}`. Available actions: {}",
                        self.server,
                        if avail.is_empty() { "(none)".into() } else { avail.join(", ") }
                    ));
                };
                if !allow(dom.name, act) {
                    return tool_error(&format!(
                        "Action `{}.{}` is not available in this session's current mode/role.",
                        dom.name, act.name
                    ));
                }
                let fq = format!("{}.{}", dom.name, act.name);
                let schema = (act.input_schema)();
                let example = (act.example)();
                let text = format!(
                    "Action `{fq}` [{}]\n{}\n\nRules: {}\n\nargs schema:\n{}\n\nCall `{}` with:\n{}",
                    act.access.label(),
                    act.summary,
                    act.notes,
                    serde_json::to_string_pretty(&schema).unwrap_or_default(),
                    self.call_tool,
                    serde_json::to_string_pretty(&json!({"action": fq, "args": example})).unwrap_or_default(),
                );
                return tool_ok(
                    &text,
                    json!({
                        "server": self.server,
                        "domain": dom.name,
                        "action": fq,
                        "name": act.name,
                        "access": act.access.label(),
                        "summary": act.summary,
                        "notes": act.notes,
                        "inputSchema": schema,
                        "example": example,
                        "context": context,
                    }),
                );
            }
        }

        // Case B: single domain overview
        if let Some(d_name) = dom_req.filter(|d| *d != "all") {
            let Some(dom) = self.domains.iter().find(|d| d.name == d_name) else {
                return self.unknown_domain_err(d_name, &allow);
            };
            let allowed: Vec<&ActionDef> = dom.actions.iter().filter(|a| allow(dom.name, a)).collect();
            if allowed.is_empty() {
                return tool_error(&format!("Domain `{d_name}` has no available actions in this session."));
            }
            let mut text = format!("Domain `{}` — {}\n\nAvailable actions:\n", dom.name, dom.summary);
            let mut rows = Vec::with_capacity(allowed.len());
            for a in &allowed {
                let fq = format!("{}.{}", dom.name, a.name);
                text.push_str(&format!("- `{fq}` [{}]: {}\n", a.access.label(), a.summary));
                rows.push(json!({
                    "action": fq,
                    "name": a.name,
                    "access": a.access.label(),
                    "summary": a.summary,
                }));
            }
            if !context.is_null() {
                text.push_str("\nCurrent context:\n");
                text.push_str(&serde_json::to_string_pretty(&context).unwrap_or_default());
                text.push('\n');
            }
            text.push_str(&format!(
                "\nCall `{}` with `{{\"action\":\"{}.<name>\"}}` (or `{{\"domain\":\"{}\",\"action\":\"all\"}}`) for full schemas, or `{}` with `{{\"action\":\"{}.<name>\",\"args\":{{...}}}}` to execute.",
                self.guide_tool, dom.name, dom.name, self.call_tool, dom.name
            ));
            return tool_ok(
                &text,
                json!({
                    "server": self.server,
                    "domain": dom.name,
                    "summary": dom.summary,
                    "context": context,
                    "actions": rows,
                }),
            );
        }

        // Case C: top-level or `"all"` overview across all permitted domains
        let show_all_actions = dom_req == Some("all") || act_req == Some("all");
        let mut text = format!("`{}` — available domains:\n", self.server);
        let mut dom_rows = Vec::new();
        for dom in self.domains {
            let allowed: Vec<&ActionDef> = dom.actions.iter().filter(|a| allow(dom.name, a)).collect();
            if allowed.is_empty() {
                continue;
            }
            if show_all_actions {
                text.push_str(&format!("\n## `{}` — {}\n", dom.name, dom.summary));
                for a in &allowed {
                    text.push_str(&format!("- `{}.{}` [{}]: {}\n", dom.name, a.name, a.access.label(), a.summary));
                }
            } else {
                let names: Vec<String> = allowed
                    .iter()
                    .map(|a| {
                        if a.access == ActionAccess::Confirm {
                            format!("{} [confirm]", a.name)
                        } else {
                            a.name.to_string()
                        }
                    })
                    .collect();
                text.push_str(&format!("- `{}`: {} ({})\n", dom.name, dom.summary, names.join(", ")));
            }
            dom_rows.push(json!({
                "domain": dom.name,
                "summary": dom.summary,
                "actions": allowed.iter().map(|a| json!({
                    "action": format!("{}.{}", dom.name, a.name),
                    "name": a.name,
                    "access": a.access.label(),
                    "summary": a.summary,
                })).collect::<Vec<_>>(),
            }));
        }
        if !context.is_null() {
            text.push_str("\nCurrent context:\n");
            text.push_str(&serde_json::to_string_pretty(&context).unwrap_or_default());
            text.push('\n');
        }
        text.push_str(&format!(
            "\nCall `{}` with `{{\"domain\":\"<domain>\"}}` or `{{\"action\":\"<domain>.<action>\"}}` for schemas, or `{}` with `{{\"action\":\"<domain>.<action>\",\"args\":{{...}}}}` to execute.",
            self.guide_tool, self.call_tool
        ));
        tool_ok(
            &text,
            json!({
                "server": self.server,
                "context": context,
                "domains": dom_rows,
            }),
        )
    }

    /// Parse and validate `yi_call` arguments, resolving `(domain, action, inner_args)` with self-correcting errors.
    pub fn parse_call(
        &self,
        raw_args: &Value,
        allow: impl Fn(&str, &ActionDef) -> Result<(), String>,
    ) -> Result<(&'static DomainEntry, &'static ActionDef, Value), Value> {
        let dom_opt = raw_args
            .get("domain")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(action_raw) = raw_args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            let avail = self.available_fq_actions(|d, a| allow(d, a).is_ok());
            return Err(tool_error(&format!(
                "Missing required `action` (format `<domain>.<action>`) for `{}`. Available actions: {}. Call `{}` for schemas.",
                self.call_tool,
                if avail.is_empty() { "(none)".into() } else { avail.join(", ") },
                self.guide_tool
            )));
        };

        let Some((dom, act)) = self.find_action(dom_opt, action_raw) else {
            let avail = self.available_fq_actions(|d, a| allow(d, a).is_ok());
            return Err(tool_error(&format!(
                "Unknown action `{action_raw}` for `{}`. Use `<domain>.<action>`. Available actions: {}. Call `{}` for schemas.",
                self.call_tool,
                if avail.is_empty() { "(none)".into() } else { avail.join(", ") },
                self.guide_tool
            )));
        };

        if let Err(reason) = allow(dom.name, act) {
            return Err(tool_error(&reason));
        }

        let inner = extract_inner_args(raw_args, act, Some(dom.name))?;
        Ok((dom, act, inner))
    }

    fn unknown_domain_err(&self, bad: &str, allow: &impl Fn(&str, &ActionDef) -> bool) -> Value {
        let avail: Vec<&str> = self
            .domains
            .iter()
            .filter(|d| d.actions.iter().any(|a| allow(d.name, a)))
            .map(|d| d.name)
            .collect();
        tool_error(&format!(
            "Unknown or unavailable domain `{bad}` for `{}`. Available domains: {}",
            self.server,
            if avail.is_empty() { "(none)".into() } else { avail.join(", ") }
        ))
    }

    fn available_fq_actions(&self, allow: impl Fn(&str, &ActionDef) -> bool) -> Vec<String> {
        let mut out = Vec::new();
        for dom in self.domains {
            for act in dom.actions {
                if allow(dom.name, act) {
                    out.push(format!("{}.{}", dom.name, act.name));
                }
            }
        }
        out
    }
}

fn extract_inner_args(raw_args: &Value, action: &ActionDef, domain_name: Option<&str>) -> Result<Value, Value> {
    let mut inner = match raw_args.get("args") {
        None | Some(Value::Null) => {
            // Allow top-level fields (other than routing/display metadata) as a fallback for models that flatten args
            let mut m = Map::new();
            if let Some(obj) = raw_args.as_object() {
                for (k, v) in obj {
                    if !matches!(
                        k.as_str(),
                        "action" | "args" | "domain" | "__tool_use_purpose" | "toolSummary"
                    ) {
                        m.insert(k.clone(), v.clone());
                    }
                }
            }
            m
        }
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            let label = match domain_name {
                Some(d) => format!("{d}.{}", action.name),
                None => action.name.to_string(),
            };
            let schema = serde_json::to_string(&(action.input_schema)()).unwrap_or_default();
            return Err(tool_error(&format!(
                "`args` must be a JSON object matching the action schema.\nExpected `args` schema for `{label}`: {schema}"
            )));
        }
    };
    inner.remove("__tool_use_purpose");
    inner.remove("toolSummary");
    Ok(Value::Object(inner))
}

/// Build a self-correcting MCP error message that includes the action's `inputSchema`.
pub fn schema_error(action: &ActionDef, msg: &str) -> Value {
    let schema = serde_json::to_string(&(action.input_schema)()).unwrap_or_default();
    tool_error(&format!("{msg}\nExpected `args` schema for `{}`: {schema}", action.name))
}

/// Build a self-correcting MCP error message with a fully-qualified `<domain>.<action>` name.
pub fn fq_schema_error(domain: &str, action: &ActionDef, msg: &str) -> Value {
    let schema = serde_json::to_string(&(action.input_schema)()).unwrap_or_default();
    tool_error(&format!(
        "{msg}\nExpected `args` schema for `{domain}.{}`: {schema}",
        action.name
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_ACTIONS: &[ActionDef] = &[
        ActionDef {
            name: "inspect",
            access: ActionAccess::ReadOnly,
            roles: ActionRoles::ALL,
            external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
            summary: "Inspect state",
            notes: "Read only",
            input_schema: || json!({"type": "object", "properties": {"id": {"type": "string"}}}),
            example: || json!({"id": "abc"}),
        },
        ActionDef {
            name: "mutate",
            access: ActionAccess::SelfMetaWrite,
            roles: ActionRoles::MAIN_AND_SIDE,
            external: ExternalPolicy::InternalOnly,
            summary: "Mutate meta",
            notes: "Self meta only",
            input_schema: || json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
            example: || json!({"name": "demo"}),
        },
    ];

    static TEST_DOMAIN: DomainSpec = DomainSpec {
        domain: "test",
        guide_tool: "test_guide",
        call_tool: "test_call",
        guide_desc: "Guide",
        call_desc: "Call",
        actions: TEST_ACTIONS,
    };

    static OTHER_ACTIONS: &[ActionDef] = &[ActionDef {
        name: "danger",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Operator),
        summary: "Dangerous action",
        notes: "Needs confirm",
        input_schema: || json!({"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]}),
        example: || json!({"target": "x"}),
    }];

    static MULTI_DOMAINS: &[DomainEntry] = &[
        DomainEntry {
            name: "alpha",
            summary: "Alpha domain",
            actions: TEST_ACTIONS,
        },
        DomainEntry {
            name: "beta",
            summary: "Beta domain",
            actions: OTHER_ACTIONS,
        },
    ];

    static MULTI: MultiDomainSpec = MultiDomainSpec {
        server: "yi_console",
        guide_tool: "yi_guide",
        call_tool: "yi_call",
        guide_desc: "Guide",
        call_desc: "Call",
        domains: MULTI_DOMAINS,
        promoted: &[],
    };

    #[test]
    fn domain_exposes_two_tools_and_filters_by_permission() {
        let schemas = TEST_DOMAIN.tool_schemas();
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas[0]["name"], "test_guide");
        assert_eq!(schemas[1]["name"], "test_call");

        let guide = TEST_DOMAIN.render_guide(None, |a| a.access == ActionAccess::ReadOnly, json!({"ok": true}));
        assert_eq!(guide["isError"], false);
        let actions = guide["structuredContent"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["name"], "inspect");

        let denied = TEST_DOMAIN.render_guide(Some("mutate"), |a| a.access == ActionAccess::ReadOnly, Value::Null);
        assert_eq!(denied["isError"], true);

        let err = TEST_DOMAIN
            .parse_call(&json!({"action": "unknown"}), |_| Ok(()))
            .unwrap_err();
        assert_eq!(err["isError"], true);
        assert!(err["content"][0]["text"].as_str().unwrap().contains("inspect, mutate"));

        let (_act, args) = TEST_DOMAIN
            .parse_call(
                &json!({"action": "mutate", "args": {"name": "x", "toolSummary": "strip"}}),
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(args, json!({"name": "x"}));

        let bad_args = TEST_DOMAIN
            .parse_call(&json!({"action": "mutate", "args": "not-an-object"}), |_| Ok(()))
            .unwrap_err();
        assert!(bad_args["content"][0]["text"].as_str().unwrap().contains("Expected `args` schema"));
    }

    #[test]
    fn multi_domain_supports_two_level_progressive_discovery_and_fq_calls() {
        let schemas = MULTI.tool_schemas();
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas[0]["name"], "yi_guide");
        assert_eq!(schemas[1]["name"], "yi_call");

        // Top-level overview filters out domains with zero allowed actions
        let top = MULTI.render_guide(None, None, |_, a| a.access == ActionAccess::ReadOnly, json!({"ro": true}));
        assert_eq!(top["isError"], false);
        let doms = top["structuredContent"]["domains"].as_array().unwrap();
        assert_eq!(doms.len(), 1);
        assert_eq!(doms[0]["domain"], "alpha");

        // Domain level
        let dom_g = MULTI.render_guide(Some("beta"), None, |_, _| true, Value::Null);
        assert_eq!(dom_g["isError"], false);
        assert_eq!(dom_g["structuredContent"]["actions"][0]["action"], "beta.danger");
        assert_eq!(dom_g["structuredContent"]["actions"][0]["access"], "confirm");

        // Action level via fq name
        let act_g = MULTI.render_guide(None, Some("beta.danger"), |_, _| true, Value::Null);
        assert_eq!(act_g["isError"], false);
        assert_eq!(act_g["structuredContent"]["action"], "beta.danger");
        assert!(act_g["content"][0]["text"].as_str().unwrap().contains("\"beta.danger\""));

        // Call via fq name & flattened args
        let (d, a, args) = MULTI
            .parse_call(&json!({"action": "beta.danger", "target": "t1", "toolSummary": "x"}), |_, _| Ok(()))
            .unwrap();
        assert_eq!(d.name, "beta");
        assert_eq!(a.name, "danger");
        assert_eq!(args, json!({"target": "t1"}));

        // Split domain + action also works
        let (d2, a2, args2) = MULTI
            .parse_call(&json!({"domain": "alpha", "action": "mutate", "args": {"name": "ok"}}), |_, _| Ok(()))
            .unwrap();
        assert_eq!(d2.name, "alpha");
        assert_eq!(a2.name, "mutate");
        assert_eq!(args2, json!({"name": "ok"}));
    }
}
