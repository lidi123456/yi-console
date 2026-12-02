//! Generic 2-tool progressive-disclosure MCP domain registry (`<domain>_guide` + `<domain>_call`).

use crate::mcp::{tool_error, tool_ok};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionAccess {
    /// Allowed everywhere including read-only review and plan modes
    ReadOnly,
    /// Mutates only the caller's own session metadata (allowed in plan mode, denied in read-only review)
    SelfMetaWrite,
    /// Mutating action (denied in plan/read-only review)
    #[allow(dead_code)]
    Write,
}

impl ActionAccess {
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::SelfMetaWrite => "self-meta",
            Self::Write => "write",
        }
    }
}

#[derive(Debug)]
pub struct ActionDef {
    pub name: &'static str,
    pub access: ActionAccess,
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

        let mut inner = match raw_args.get("args") {
            None | Some(Value::Null) => {
                // Allow top-level fields (other than metadata/action) as a fallback for models that flatten args
                let mut m = Map::new();
                if let Some(obj) = raw_args.as_object() {
                    for (k, v) in obj {
                        if !matches!(k.as_str(), "action" | "args" | "__tool_use_purpose" | "toolSummary") {
                            m.insert(k.clone(), v.clone());
                        }
                    }
                }
                m
            }
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                return Err(schema_error(
                    action,
                    "`args` must be a JSON object matching the action schema.",
                ));
            }
        };
        inner.remove("__tool_use_purpose");
        inner.remove("toolSummary");
        Ok((action, Value::Object(inner)))
    }
}

/// Build a self-correcting MCP error message that includes the action's `inputSchema`.
pub fn schema_error(action: &ActionDef, msg: &str) -> Value {
    let schema = serde_json::to_string(&(action.input_schema)()).unwrap_or_default();
    tool_error(&format!("{msg}\nExpected `args` schema for `{}`: {schema}", action.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_ACTIONS: &[ActionDef] = &[
        ActionDef {
            name: "inspect",
            access: ActionAccess::ReadOnly,
            summary: "Inspect state",
            notes: "Read only",
            input_schema: || json!({"type": "object", "properties": {"id": {"type": "string"}}}),
            example: || json!({"id": "abc"}),
        },
        ActionDef {
            name: "mutate",
            access: ActionAccess::SelfMetaWrite,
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

    #[test]
    fn domain_exposes_two_tools_and_filters_by_permission() {
        let schemas = TEST_DOMAIN.tool_schemas();
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas[0]["name"], "test_guide");
        assert_eq!(schemas[1]["name"], "test_call");

        // Read-only filter hides mutate in guide and rejects it in parse_call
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
}
