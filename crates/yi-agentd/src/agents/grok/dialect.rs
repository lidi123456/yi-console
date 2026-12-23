//! xAI Grok Build CLI ACP protocol dialect (`grok agent --no-leader stdio`).
//!
//! Handles Grok Build's ACP handshake, `_meta` session options (`yoloMode`, `autoMode`,
//! `modelId`, `reasoningEffort`), live permission transitions (`session/set_mode` +
//! `_x.ai/yolo_mode_changed`), thought-level effort (`reasoning_effort`), mid-turn
//! interjections (`_x.ai/interject`), reverse interactive prompts (`_x.ai/ask_user_question`,
//! `_x.ai/exit_plan_mode`), session status/compaction notifications (`_x.ai/session_notification`),
//! and turn usage accounting (`PromptResponse._meta.usage` with uncached-input normalization).

use crate::adapters::acp::dialect::DialectInterruptEffect;
use crate::adapters::acp::{
    build_prompt_blocks, config_model_option, is_auth_error, set_model_with_dialect, AcpDialect,
    Pending, State,
};
use crate::adapters::{Prompt, StartSpec};
use crate::agents::common::acp_effort::AcpEffortTracker;
use crate::agents::common::non_empty_str;
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::time::Duration;
use yi_proto::{
    ErrorDetail, EventBody, PermissionOption, Question, QuestionAnswer, QuestionOption, Usage,
};

const STARTUP_STDOUT_CAP: usize = 20;
const TICKS_PER_USD: f64 = 1e10;

/// Normalize Grok's two possible extension wire envelopes:
/// - direct: `method = "_x.ai/foo"` (or `"x.ai/foo"`), `params = { ... }`
/// - wrapped: `method = "_x.ai/foo"`, `params = { "method": "x.ai/foo", "params": { ... } }`
pub(crate) fn unwrap_xai_ext<'a>(method: &'a str, params: &'a Value) -> (&'a str, &'a Value) {
    let stripped = method.strip_prefix('_').unwrap_or(method);
    if let (Some(inner_method), Some(inner_params)) = (
        params.get("method").and_then(Value::as_str),
        params.get("params"),
    ) {
        (inner_method.strip_prefix('_').unwrap_or(inner_method), inner_params)
    } else {
        (stripped, params)
    }
}

/// Extract the real tool name from Grok's `_meta["x.ai/tool"]` payload (`name`, then `label`).
pub(crate) fn extract_grok_tool_name(u: &Value) -> Option<&str> {
    let tool = &u["_meta"]["x.ai/tool"];
    non_empty_str(&tool["name"]).or_else(|| non_empty_str(&tool["label"]))
}

/// Classify a Grok ACP `available_commands_update` entry using its `_meta.scope` (skills)
/// and `_meta.workflowSource` / `_meta.workflowPath` (workflows):
/// - `"repo"` / `"local"` / `"project"` / `"workspace"` -> `Some("repo")` (excluded from cold cache)
/// - `"user"` / `"config"` / `"server"` / `"plugin"` / `"global"` -> `Some("user")` (excluded from cold cache)
/// - `"bundled"` / `"builtin"` / `"system"` -> `Some("system")` (cached with built-in commands)
/// - absent -> `None` (built-in slash command such as `/compact`, `/clear`, `/plan`)
pub(crate) fn classify_grok_command_skill(cmd: &Value, cwd: &Path) -> Option<&'static str> {
    let meta = &cmd["_meta"];
    if let Some(scope) = non_empty_str(&meta["scope"]) {
        return match scope.to_ascii_lowercase().as_str() {
            "repo" | "local" | "project" | "workspace" => Some("repo"),
            "bundled" | "builtin" | "system" => Some("system"),
            "user" | "config" | "server" | "plugin" | "global" => Some("user"),
            _ => None,
        };
    }
    if let Some(ws) = non_empty_str(&meta["workflowSource"])
        .or_else(|| non_empty_str(&meta["workflow_source"]))
    {
        return match ws.to_ascii_lowercase().as_str() {
            "repo" | "local" | "project" | "workspace" => Some("repo"),
            "bundled" | "builtin" | "system" => Some("system"),
            _ => Some("user"),
        };
    }
    if let Some(wp) = non_empty_str(&meta["workflowPath"])
        .or_else(|| non_empty_str(&meta["workflow_path"]))
    {
        let p = Path::new(wp);
        if !cwd.as_os_str().is_empty() && p.starts_with(cwd) {
            return Some("repo");
        }
        return Some("user");
    }
    None
}

/// Convert Grok's `PromptUsage` / `UsageSummary` JSON object into Yi Console's `Usage`.
///
/// In Grok ACP (`PromptUsage`) and `usage.json`:
/// - `inputTokens` is the FULL input sum (including `cachedReadTokens` and `cacheCreationTokens`).
/// - `reasoningTokens` is already a subset of `outputTokens`.
/// - `costUsdTicks` (1e10 ticks = $1 USD) is trusted only when neither `usageIsIncomplete` nor
///   `costIsPartial` is set.
///
/// Yi Console's `Usage::input_tokens` represents UNCACHED input tokens because
/// `stats::usage_tokens` computes `input + output + cache_read + cache_write`.
pub(crate) fn parse_grok_usage_object(obj: &Value) -> Option<Usage> {
    if !obj.is_object() {
        return None;
    }
    let u = |k: &str| obj[k].as_u64().unwrap_or(0);
    let raw_input = u("inputTokens").max(u("input_tokens"));
    let output = u("outputTokens").max(u("output_tokens"));
    let cache_read = u("cachedReadTokens")
        .max(u("cached_read_tokens"))
        .max(u("cacheReadTokens"))
        .max(u("cache_read_input_tokens"));
    let cache_write = u("cacheCreationTokens")
        .max(u("cache_creation_tokens"))
        .max(u("cacheWriteTokens"))
        .max(u("cache_creation_input_tokens"));
    // If the payload already uses snake_case `input_tokens` alongside `cache_read_input_tokens`
    // (headless projection), `input_tokens` is already uncached; for camelCase `inputTokens`
    // (ACP `PromptUsage` & `usage.json`), subtract cached buckets.
    let uncached_input = if obj.get("inputTokens").is_some() {
        raw_input
            .saturating_sub(cache_read)
            .saturating_sub(cache_write)
    } else {
        raw_input
    };
    let incomplete = obj["usageIsIncomplete"].as_bool().unwrap_or(false)
        || obj["usage_is_incomplete"].as_bool().unwrap_or(false);
    let partial = obj["costIsPartial"].as_bool().unwrap_or(false)
        || obj["cost_is_partial"].as_bool().unwrap_or(false);
    let cost_usd = if incomplete || partial {
        0.0
    } else if let Some(ticks) = obj["costUsdTicks"]
        .as_i64()
        .or_else(|| obj["cost_usd_ticks"].as_i64())
        .filter(|&t| t > 0)
    {
        ticks as f64 / TICKS_PER_USD
    } else {
        obj["totalCostUsd"]
            .as_f64()
            .or_else(|| obj["total_cost_usd"].as_f64())
            .filter(|c| c.is_finite() && *c > 0.0)
            .unwrap_or(0.0)
    };
    let any = uncached_input + output + cache_read + cache_write > 0 || cost_usd > 0.0;
    any.then_some(Usage {
        input_tokens: uncached_input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        cost_usd,
        credits: 0.0,
    })
}

fn permission_flags(perm: &str) -> (bool, bool, &'static str) {
    match perm {
        "bypass" => (true, false, "always-approve"),
        "auto" => (false, true, "auto"),
        "ask" => (false, false, "ask"),
        _ => (false, false, "default"),
    }
}

fn build_yolo_mode_notification(perm: &str) -> Value {
    let (yolo, auto, word) = permission_flags(perm);
    json!({
        "jsonrpc": "2.0",
        "method": "_x.ai/yolo_mode_changed",
        "params": {
            "yolo_mode": yolo,
            "auto_mode": auto,
            "permission_mode": word,
        }
    })
}

fn build_session_meta(spec: &StartSpec, is_new: bool) -> serde_json::Map<String, Value> {
    let mut meta = serde_json::Map::new();
    let (yolo, auto, _) = permission_flags(&spec.permission_mode);
    if yolo {
        meta.insert("yoloMode".into(), json!(true));
    } else if auto {
        meta.insert("autoMode".into(), json!(true));
    }
    if is_new {
        if let Some(m) = spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            meta.insert("modelId".into(), json!(m));
        }
    }
    if let Some(eff) = spec
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta.insert("reasoningEffort".into(), json!(eff));
    }
    meta
}

fn is_grok_missing_session(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("path not found")
        || low.contains("fs_not_found")
        || low.contains("no such session")
        || low.contains("unknown session")
        || (low.contains("session") && (low.contains("not found") || low.contains("does not exist")))
}

fn is_grok_auth_error(msg: &str) -> bool {
    if is_auth_error(msg) {
        return true;
    }
    let low = msg.to_ascii_lowercase();
    low.contains("xai_api_key")
        || low.contains("grok login")
        || low.contains("invalid or expired credentials")
        || low.contains("authentication required")
        || low.contains("not authenticated")
}

#[derive(Clone)]
enum PendingGrokInteraction {
    AskUserQuestion {
        rpc_id: Value,
        /// `(question_id, question_text, option_labels)` so Yi Console answers map back to `{ question_text: [labels] }`.
        questions: Vec<(String, String, Vec<String>)>,
    },
    ExitPlanMode {
        rpc_id: Value,
    },
}

struct PendingGrokSteer {
    rpc_id: u64,
    send_seq: u64,
    prompt: Prompt,
}

pub struct GrokDialect {
    http_mcp_ok: bool,
    http_mcp_warned: bool,
    model_config_id: Option<String>,
    model_fallback_tried: bool,
    model_context_tokens: HashMap<String, u64>,
    active_model_id: Option<String>,
    effort: AcpEffortTracker,
    synced_perm_flags: Option<(bool, bool)>,
    pre_plan_perm: String,
    cached_cwd: String,
    cached_mcp: Vec<Value>,
    cached_new_meta: serde_json::Map<String, Value>,
    compact_trigger: Option<String>,
    interactions: HashMap<String, PendingGrokInteraction>,
    interaction_seq: u64,
    steers: Vec<PendingGrokSteer>,
    interject_seq: u64,
    startup_stdout_tail: VecDeque<String>,
}

impl Default for GrokDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl GrokDialect {
    pub fn new() -> Self {
        Self {
            http_mcp_ok: false,
            http_mcp_warned: false,
            model_config_id: None,
            model_fallback_tried: false,
            model_context_tokens: HashMap::new(),
            active_model_id: None,
            effort: AcpEffortTracker::new("reasoning_effort"),
            synced_perm_flags: None,
            pre_plan_perm: "default".into(),
            cached_cwd: String::new(),
            cached_mcp: Vec::new(),
            cached_new_meta: serde_json::Map::new(),
            compact_trigger: None,
            interactions: HashMap::new(),
            interaction_seq: 0,
            steers: Vec::new(),
            interject_seq: 0,
            startup_stdout_tail: VecDeque::new(),
        }
    }

    fn record_model_context_windows(&mut self, models_obj: &Value) {
        if let Some(cur) = non_empty_str(&models_obj["currentModelId"]) {
            self.active_model_id = Some(cur.to_string());
        }
        for m in models_obj["availableModels"].as_array().into_iter().flatten() {
            let Some(id) = non_empty_str(&m["modelId"]) else {
                continue;
            };
            if let Some(ctx) = m["_meta"]["totalContextTokens"]
                .as_u64()
                .filter(|&n| n > 0)
            {
                self.model_context_tokens.insert(id.to_string(), ctx);
            }
        }
    }

    fn current_context_window(&self, st: &State) -> Option<u64> {
        let active = st
            .model_current
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.active_model_id.as_deref());
        if let Some(m) = active {
            return self.model_context_tokens.get(m).copied();
        }
        (self.model_context_tokens.len() == 1)
            .then(|| self.model_context_tokens.values().next().copied())
            .flatten()
    }

    fn push_startup_stdout(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.startup_stdout_tail.len() >= STARTUP_STDOUT_CAP {
            self.startup_stdout_tail.pop_front();
        }
        self.startup_stdout_tail.push_back(trimmed.to_string());
    }

    fn format_startup_diagnostics(
        &self,
        stderr: &[String],
        env: &BTreeMap<String, String>,
    ) -> Option<String> {
        let mut sections = Vec::new();
        if !stderr.is_empty() {
            let joined = crate::acp_agents::scrub_secrets(&stderr.join("\n"), env);
            sections.push(format!("stderr:\n{}", crate::util::truncate(&joined, 2000)));
        }
        if !self.startup_stdout_tail.is_empty() {
            let lines: Vec<&str> = self.startup_stdout_tail.iter().map(String::as_str).collect();
            let joined = crate::acp_agents::scrub_secrets(&lines.join("\n"), env);
            sections.push(format!(
                "non-JSON stdout:\n{}",
                crate::util::truncate(&joined, 2000)
            ));
        }
        (!sections.is_empty()).then(|| sections.join("\n\n"))
    }

    fn maybe_sync_permission_flags(&mut self, st: &State) -> Option<Value> {
        if st.session_id.is_none() || st.loading {
            return None;
        }
        if st.perm != "plan" {
            self.pre_plan_perm = st.perm.clone();
        }
        let (yolo, auto, _) = permission_flags(&st.perm);
        if self.synced_perm_flags == Some((yolo, auto)) {
            return None;
        }
        self.synced_perm_flags = Some((yolo, auto));
        Some(build_yolo_mode_notification(&st.perm))
    }

    fn build_new_session_req(&self, st: &mut State, mcp: Vec<Value>) -> Value {
        let mut params = json!({
            "cwd": self.cached_cwd,
            "mcpServers": mcp,
        });
        if !self.cached_new_meta.is_empty() {
            params["_meta"] = Value::Object(self.cached_new_meta.clone());
        }
        st.req(Pending::Session, "session/new", params)
    }

    fn handle_ask_user_question(
        &mut self,
        em: &Emitter,
        rpc_id: &Value,
        params: &Value,
    ) -> Vec<Value> {
        let raw_questions = params["questions"].as_array().cloned().unwrap_or_default();
        if raw_questions.is_empty() {
            return vec![json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": { "outcome": "cancelled" }
            })];
        }
        let mut ui_questions = Vec::with_capacity(raw_questions.len());
        let mut stored = Vec::with_capacity(raw_questions.len());
        for (q_idx, q) in raw_questions.iter().enumerate() {
            let qid = format!("q{q_idx}");
            let text = q["question"].as_str().unwrap_or("").trim().to_string();
            let header = q["header"].as_str().unwrap_or("").trim().to_string();
            let multi_select = q["multiSelect"]
                .as_bool()
                .or_else(|| q["multi_select"].as_bool())
                .unwrap_or(false);
            let mut opts = Vec::new();
            let mut labels = Vec::new();
            for o in q["options"].as_array().into_iter().flatten() {
                let label = o["label"].as_str().unwrap_or("").trim().to_string();
                if label.is_empty() {
                    continue;
                }
                let description = o["description"].as_str().unwrap_or("").trim().to_string();
                labels.push(label.clone());
                opts.push(QuestionOption {
                    id: label.clone(),
                    label,
                    description,
                    label_key: None,
                });
            }
            stored.push((qid.clone(), text.clone(), labels));
            ui_questions.push(Question {
                id: qid,
                question: text,
                header,
                options: opts,
                multi_select,
                allow_other: true,
                secret: false,
            });
        }

        self.interaction_seq += 1;
        let tc_id = params["toolCallId"]
            .as_str()
            .or_else(|| params["tool_call_id"].as_str())
            .unwrap_or("");
        let rid = if tc_id.is_empty() {
            format!("grok_q:{}", self.interaction_seq)
        } else {
            format!("grok_q:{tc_id}:{}", self.interaction_seq)
        };
        let title = ui_questions
            .first()
            .map(|q| {
                if !q.header.is_empty() {
                    q.header.clone()
                } else {
                    crate::util::truncate(&q.question, 100)
                }
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Grok has a question".into());

        self.interactions.insert(
            rid.clone(),
            PendingGrokInteraction::AskUserQuestion {
                rpc_id: rpc_id.clone(),
                questions: stored,
            },
        );
        em.event(EventBody::PermissionRequest {
            request_id: rid,
            tool_name: "ask_question".into(),
            title,
            title_detail: None,
            input: params.clone(),
            options: crate::adapters::question_options(),
            questions: ui_questions,
        });
        vec![]
    }

    fn handle_exit_plan_mode(
        &mut self,
        em: &Emitter,
        rpc_id: &Value,
        params: &Value,
    ) -> Vec<Value> {
        self.interaction_seq += 1;
        let tc_id = params["toolCallId"]
            .as_str()
            .or_else(|| params["tool_call_id"].as_str())
            .unwrap_or("");
        let rid = if tc_id.is_empty() {
            format!("grok_plan:{}", self.interaction_seq)
        } else {
            format!("grok_plan:{tc_id}:{}", self.interaction_seq)
        };
        self.interactions.insert(
            rid.clone(),
            PendingGrokInteraction::ExitPlanMode {
                rpc_id: rpc_id.clone(),
            },
        );
        let options = vec![
            PermissionOption {
                id: "approve".into(),
                label: "Approve plan".into(),
                kind: "allow_once".into(),
                label_key: Some("perm.allow".into()),
            },
            PermissionOption {
                id: "cancelled".into(),
                label: "Reject".into(),
                kind: "reject_once".into(),
                label_key: Some("perm.deny".into()),
            },
        ];
        em.event(EventBody::PermissionRequest {
            request_id: rid,
            tool_name: "exit_plan_mode".into(),
            title: "Approve plan and start implementation".into(),
            title_detail: None,
            input: params.clone(),
            options,
            questions: vec![],
        });
        vec![]
    }
}

impl AcpDialect for GrokDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn acp_arg(&self) -> &'static str {
        "agent"
    }

    fn probe_args(&self) -> Vec<String> {
        vec!["agent".into(), "--no-leader".into(), "stdio".into()]
    }

    fn build_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut args = vec!["agent".into(), "--no-leader".into()];
        args.extend(spec.extra_args.iter().cloned());
        args.push("stdio".into());
        args
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "Grok"
    }

    fn login_command(&self) -> &'static str {
        "grok login --device-auth"
    }

    fn init_state(&mut self, st: &mut State, spec: &StartSpec) {
        st.native_modes = true;
        if spec.permission_mode != "plan" {
            self.pre_plan_perm = spec.permission_mode.clone();
        }
        self.effort.init(spec);
    }

    fn client_capabilities(&self) -> Value {
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}}
        })
    }

    fn startup_timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(60))
    }

    fn on_non_json_stdout(&mut self, st: &mut State, line: &str) {
        if st.session_id.is_none() {
            self.push_startup_stdout(line);
        }
    }

    fn on_startup_timeout(
        &self,
        _st: &State,
        _spec: &StartSpec,
        stderr: &[String],
        env: &BTreeMap<String, String>,
        display_name: &str,
    ) -> (String, Option<ErrorDetail>) {
        match self.format_startup_diagnostics(stderr, env) {
            Some(diag) => (
                format!("{display_name} did not complete ACP handshake within 60 seconds.\n{diag}"),
                Some(
                    ErrorDetail::new("acp.startupTimeoutDiag")
                        .param("name", display_name)
                        .param("diagnostics", diag),
                ),
            ),
            None => (
                format!("{display_name} did not complete ACP handshake within 60 seconds. Check command, arguments, sign-in, and network."),
                Some(ErrorDetail::new("acp.startupTimeout").param("name", display_name)),
            ),
        }
    }

    fn capture_pre_exit_stderr(&self, st: &State, killed: bool, fatal_present: bool) -> bool {
        !killed && !fatal_present && st.session_id.is_none()
    }

    fn format_exit_message(
        &self,
        st: &State,
        killed: bool,
        fatal_present: bool,
        pre_exit_stderr: &[String],
        env: &BTreeMap<String, String>,
        display_name: &str,
        mut msg: Option<String>,
    ) -> Option<String> {
        if let Some(m) = msg.as_mut() {
            *m = crate::acp_agents::scrub_secrets(m, env);
        }
        if !killed && !fatal_present && st.session_id.is_none() {
            let diag = self.format_startup_diagnostics(
                if msg.is_some() { &[] } else { pre_exit_stderr },
                env,
            );
            if let Some(diag) = diag {
                msg = Some(match msg {
                    Some(m) => format!("{m}\n{diag}"),
                    None => format!("{display_name} exited before completing ACP handshake.\n{diag}"),
                });
            }
        }
        msg
    }

    fn strict_http_mcp(&self) -> bool {
        false
    }

    fn on_init_result(&mut self, st: &mut State, r: &Value, http_mcp_ok: bool) {
        self.http_mcp_ok = http_mcp_ok;
        self.record_model_context_windows(&r["_meta"]["modelState"]);
        // Grok's `prompt_parser` and `x.ai/interject` natively accept `ContentBlock::Image`
        // blocks even though `initialize.promptCapabilities` only advertises `embeddedContext`.
        st.image_ok = true;
    }

    fn filter_mcp_servers(&mut self, _st: &mut State, spec: &StartSpec, em: &Emitter) -> Vec<Value> {
        if !spec.acp_pass_mcp {
            return vec![];
        }
        if self.http_mcp_ok {
            return spec.mcp_servers.clone();
        }
        let mut kept = Vec::with_capacity(spec.mcp_servers.len());
        let mut skipped_names = Vec::new();
        for srv in &spec.mcp_servers {
            if srv["type"] == "http" {
                if let Some(name) = srv["name"].as_str() {
                    skipped_names.push(name.to_string());
                }
            } else {
                kept.push(srv.clone());
            }
        }
        if !skipped_names.is_empty() && !self.http_mcp_warned {
            self.http_mcp_warned = true;
            let list = skipped_names.join(", ");
            em.event(EventBody::system_coded(
                ErrorDetail::new("acp.httpMcpSkipped")
                    .param("name", "Grok")
                    .param("servers", list.clone()),
                format!(
                    "Grok does not advertise HTTP MCP support; skipped HTTP MCP server(s): {list}"
                ),
            ));
        }
        kept
    }

    fn allow_implicit_auth_method(&self) -> bool {
        false
    }

    fn allow_auto_authenticate_on_error(&self, _spec: &StartSpec) -> bool {
        false
    }

    fn open_session_request(&mut self, st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
        let mcp = self.filter_mcp_servers(st, spec, em);
        self.cached_cwd = spec.cwd.display().to_string();
        self.cached_mcp = mcp.clone();
        self.cached_new_meta = build_session_meta(spec, true);
        let (yolo, auto, _) = permission_flags(&spec.permission_mode);
        self.synced_perm_flags = Some((yolo, auto));

        match &spec.resume {
            Some(sid) if !spec.replay && st.can_resume => {
                st.resumed = true;
                st.record_replay = false;
                st.replay_skip = 0;
                st.replay_users = 0;
                st.loading = true;
                let meta = build_session_meta(spec, false);
                let mut params = json!({
                    "sessionId": sid,
                    "cwd": self.cached_cwd,
                    "mcpServers": mcp,
                });
                if !meta.is_empty() {
                    params["_meta"] = Value::Object(meta);
                }
                st.req(Pending::Resume, "session/resume", params)
            }
            Some(sid) => {
                st.resumed = true;
                st.record_replay = spec.replay;
                st.replay_skip = spec.replay_skip;
                st.replay_users = 0;
                st.loading = true;
                let meta = build_session_meta(spec, false);
                let mut params = json!({
                    "sessionId": sid,
                    "cwd": self.cached_cwd,
                    "mcpServers": mcp,
                });
                if !meta.is_empty() {
                    params["_meta"] = Value::Object(meta);
                }
                st.req(Pending::Load, "session/load", params)
            }
            None => self.build_new_session_request(st, spec, mcp),
        }
    }

    fn build_new_session_request(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        mcp_servers: Vec<Value>,
    ) -> Value {
        self.cached_cwd = spec.cwd.display().to_string();
        self.cached_mcp = mcp_servers.clone();
        self.cached_new_meta = build_session_meta(spec, true);
        let (yolo, auto, _) = permission_flags(&spec.permission_mode);
        self.synced_perm_flags = Some((yolo, auto));
        self.build_new_session_req(st, mcp_servers)
    }

    fn is_missing_session_error(&self, msg: &str) -> bool {
        is_grok_missing_session(msg)
    }

    fn resolve_tool_name<'a>(&self, u: &'a Value) -> Option<&'a str> {
        extract_grok_tool_name(u)
    }

    fn on_resume_error(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        msg: &str,
    ) -> Result<Vec<Value>, String> {
        if is_grok_missing_session(msg) || spec.account_handoff.is_some() {
            let mcp = self.cached_mcp.clone();
            return Ok(vec![crate::adapters::acp::fallback_to_new_session_with_dialect(
                st, spec, em, mcp, false, self,
            )]);
        }
        // Retry with `session/load` for any non-auth, non-missing resume error.
        let Some(sid) = spec.resume.as_deref() else {
            return Err(self.format_auth_error(st, spec, msg));
        };
        st.resumed = true;
        st.record_replay = spec.replay;
        st.replay_skip = spec.replay_skip;
        st.replay_users = 0;
        st.loading = true;
        let meta = build_session_meta(spec, false);
        let mut params = json!({
            "sessionId": sid,
            "cwd": self.cached_cwd,
            "mcpServers": self.cached_mcp.clone(),
        });
        if !meta.is_empty() {
            params["_meta"] = Value::Object(meta);
        }
        Ok(vec![st.req(Pending::Load, "session/load", params)])
    }

    /// Grok ACP `session/set_mode` handles `default`, `plan`, and `ask`.
    /// `acceptEdits`, `auto`, and `bypass` stay on ACP `default` while live approval policy is
    /// synchronized via `_x.ai/yolo_mode_changed` and Yi Console's edit-approval filter.
    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        match perm {
            "plan" => "plan",
            "ask" => "ask",
            "" | "default" | "acceptEdits" | "auto" | "bypass" => "default",
            other => other,
        }
    }

    fn unmap_native_mode<'a>(&'a self, mode_id: &'a str, cur_perm: &str) -> &'a str {
        match mode_id {
            "plan" => "plan",
            "ask" => "ask",
            "default" => match cur_perm {
                "acceptEdits" => "acceptEdits",
                "auto" => "auto",
                "bypass" => "bypass",
                "plan" => {
                    let prev = self.pre_plan_perm.as_str();
                    if !prev.is_empty() && prev != "plan" {
                        prev
                    } else {
                        "default"
                    }
                }
                _ => "default",
            },
            other => other,
        }
    }

    fn on_session_models(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        r: &Value,
        is_new: bool,
        out: &mut Vec<Value>,
    ) {
        self.record_model_context_windows(&r["models"]);
        if let Some((cid, _)) = config_model_option(r) {
            self.model_config_id = Some(cid);
        }
        let mut tracker = std::mem::take(&mut self.effort);
        tracker.on_session_models(self, st, spec, em, r, is_new, out);
        self.effort = tracker;
    }

    fn build_model_set(&self, st: &mut State, sid: &str, model: &str) -> Value {
        if let Some(cid) = self.model_config_id.as_deref() {
            st.req(
                Pending::SetModel,
                "session/set_config_option",
                json!({"sessionId": sid, "configId": cid, "value": model}),
            )
        } else {
            st.req(
                Pending::SetModel,
                "session/set_model",
                json!({"sessionId": sid, "modelId": model}),
            )
        }
    }

    fn on_set_model_error_fallback(
        &mut self,
        st: &mut State,
        code: Option<i64>,
        target: &str,
    ) -> Option<Value> {
        if self.model_config_id.is_none()
            && !self.model_fallback_tried
            && code == Some(-32601)
            && !target.is_empty()
        {
            self.model_config_id = Some("model".into());
            self.model_fallback_tried = true;
            return Some(set_model_with_dialect(st, self, target));
        }
        None
    }

    fn on_model_switch_pre_replace(&mut self, st: &mut State, em: &Emitter, m: &str, r: &Value) {
        if !m.is_empty() {
            self.active_model_id = Some(m.to_string());
        }
        self.record_model_context_windows(&r["models"]);
        if let Some((cid, _)) = config_model_option(r) {
            self.model_config_id = Some(cid);
        }
        self.effort.on_model_switch_pre_replace(st, em, m, r);
    }

    fn on_set_effort(&mut self, st: &mut State, effort: String) -> Option<Value> {
        self.effort.on_set_effort(st, effort)
    }

    fn on_set_effort_result(&mut self, _st: &mut State, em: &Emitter, r: &Value) {
        self.effort.on_set_effort_result(em, r);
    }

    fn on_set_effort_error(&mut self, _st: &mut State, em: &Emitter, msg: String) {
        self.effort.on_set_effort_error(em, msg);
    }

    fn on_config_option_update(&mut self, st: &mut State, em: &Emitter, u: &Value) {
        if let Some((cid, _)) = config_model_option(u) {
            self.model_config_id = Some(cid);
        }
        self.effort.on_config_option_update(st, em, u);
        if let Some(m) = st.model_current.as_deref().filter(|s| !s.is_empty()) {
            self.active_model_id = Some(m.to_string());
        }
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        let mut out = Vec::new();
        if let Some(m) = self.effort.next_outbound(st) {
            out.push(m);
        }
        if let Some(m) = self.maybe_sync_permission_flags(st) {
            out.push(m);
        }
        out
    }

    fn supports_mid_turn_steer(&self, _st: &State, _next: &Prompt) -> bool {
        true
    }

    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        em: &Emitter,
        sid: String,
        seq: u64,
        next: Prompt,
    ) -> Option<Value> {
        self.interject_seq += 1;
        let interjection_id = format!("yi-steer-{}", self.interject_seq);
        let content = build_prompt_blocks(st, em, &next, false);
        let params = if content.is_empty() {
            json!({
                "sessionId": sid,
                "text": next.text,
                "interjectionId": interjection_id,
            })
        } else {
            json!({
                "sessionId": sid,
                "text": next.text,
                "interjectionId": interjection_id,
                "content": content,
            })
        };
        let req = st.req(Pending::Steer, "_x.ai/interject", params);
        self.steers.push(PendingGrokSteer {
            rpc_id: st.next_id,
            send_seq: seq,
            prompt: next,
        });
        Some(req)
    }

    fn on_steer_result(&mut self, st: &mut State, id: u64, r: &Value) {
        if let Some(pos) = self.steers.iter().position(|s| s.rpc_id == id) {
            let entry = self.steers.remove(pos);
            if r["status"].as_str() != Some("queued") {
                st.insert_queued(entry.send_seq, entry.prompt);
            }
        }
    }

    fn on_steer_error(&mut self, st: &mut State, id: u64) {
        if let Some(pos) = self.steers.iter().position(|s| s.rpc_id == id) {
            let entry = self.steers.remove(pos);
            st.insert_queued(entry.send_seq, entry.prompt);
        }
    }

    fn on_prompt_aborted(&mut self, _st: &mut State, _out: &mut Vec<Value>) {
        self.steers.clear();
    }

    fn on_prompt_final_error_cleanup(&mut self) {
        self.steers.clear();
        self.compact_trigger = None;
    }

    fn on_interrupt_prepare(&mut self, _st: &mut State, em: &Emitter) -> DialectInterruptEffect {
        let had_active_state = !self.steers.is_empty() || !self.interactions.is_empty();
        self.steers.clear();
        self.compact_trigger = None;
        let mut outbound = Vec::new();
        for (rid, pending) in self.interactions.drain() {
            let (rpc_id, result) = match pending {
                PendingGrokInteraction::AskUserQuestion { rpc_id, .. } => {
                    (rpc_id, json!({ "outcome": "cancelled" }))
                }
                PendingGrokInteraction::ExitPlanMode { rpc_id } => {
                    (rpc_id, json!({ "outcome": "cancelled" }))
                }
            };
            outbound.push(json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": result,
            }));
            em.event(EventBody::PermissionResolved {
                request_id: rid,
                option_id: "cancelled".into(),
                answers: vec![],
            });
        }
        DialectInterruptEffect {
            outbound,
            had_active_state,
            had_clearing_steer: false,
            emitted_turn_end: false,
        }
    }

    fn on_custom_request(
        &mut self,
        st: &mut State,
        _spec: &StartSpec,
        em: &Emitter,
        rpc_id: &Value,
        method: &str,
        params: &Value,
    ) -> Option<Vec<Value>> {
        let (norm_method, norm_params) = unwrap_xai_ext(method, params);
        match norm_method {
            "x.ai/ask_user_question" => {
                crate::adapters::acp::flush_with_dialect(st, em, self);
                Some(self.handle_ask_user_question(em, rpc_id, norm_params))
            }
            "x.ai/exit_plan_mode" => {
                crate::adapters::acp::flush_with_dialect(st, em, self);
                Some(self.handle_exit_plan_mode(em, rpc_id, norm_params))
            }
            _ => None,
        }
    }

    fn has_open_interactions(&self) -> bool {
        !self.interactions.is_empty()
    }

    fn has_custom_interaction(&self, request_id: &str) -> bool {
        self.interactions.contains_key(request_id)
    }

    fn resolve_custom_interaction(
        &mut self,
        request_id: &str,
        option_id: &str,
        answers: &[QuestionAnswer],
        em: &Emitter,
    ) -> Option<Value> {
        let pending = self.interactions.remove(request_id)?;
        let cancelled = option_id == "cancelled"
            || option_id == "reject"
            || option_id == yi_proto::QUESTION_SKIP;
        match pending {
            PendingGrokInteraction::AskUserQuestion { rpc_id, questions } => {
                let result = if cancelled {
                    json!({ "outcome": "cancelled" })
                } else {
                    let mut answer_map = serde_json::Map::new();
                    let mut annotations = serde_json::Map::new();
                    for (idx, (qid, q_text, opt_labels)) in questions.iter().enumerate() {
                        let ans = answers
                            .iter()
                            .find(|a| a.question_id == *qid)
                            .or_else(|| answers.get(idx));
                        let Some(ans) = ans else {
                            continue;
                        };
                        let selected: Vec<String> = ans
                            .selected
                            .iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let free_text = ans.text.trim();
                        if !selected.is_empty() {
                            if !opt_labels.is_empty()
                                && selected.len() == 1
                                && !opt_labels.contains(&selected[0])
                            {
                                answer_map.insert(q_text.clone(), json!(["Other"]));
                                annotations.insert(
                                    q_text.clone(),
                                    json!({ "notes": selected[0] }),
                                );
                            } else {
                                answer_map.insert(q_text.clone(), json!(selected));
                                if !free_text.is_empty() {
                                    annotations.insert(
                                        q_text.clone(),
                                        json!({ "notes": free_text }),
                                    );
                                }
                            }
                        } else if !free_text.is_empty() {
                            answer_map.insert(q_text.clone(), json!(["Other"]));
                            annotations.insert(
                                q_text.clone(),
                                json!({ "notes": free_text }),
                            );
                        }
                    }
                    let mut obj = json!({
                        "outcome": "accepted",
                        "answers": answer_map,
                    });
                    if !annotations.is_empty() {
                        obj["annotations"] = Value::Object(annotations);
                    }
                    obj
                };
                em.event(EventBody::PermissionResolved {
                    request_id: request_id.to_string(),
                    option_id: option_id.to_string(),
                    answers: if cancelled { vec![] } else { answers.to_vec() },
                });
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": result,
                }))
            }
            PendingGrokInteraction::ExitPlanMode { rpc_id } => {
                let outcome = if cancelled { "cancelled" } else { "approved" };
                em.event(EventBody::PermissionResolved {
                    request_id: request_id.to_string(),
                    option_id: option_id.to_string(),
                    answers: vec![],
                });
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": { "outcome": outcome },
                }))
            }
        }
    }

    fn on_custom_notification(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        method: &str,
        params: &Value,
    ) {
        let (norm_method, norm_params) = unwrap_xai_ext(method, params);
        if norm_method == "x.ai/models/update" {
            self.record_model_context_windows(norm_params);
            if !st.loading && st.switching.is_none() && st.queued_model.is_none() {
                if let Some(cur) = non_empty_str(&norm_params["currentModelId"]) {
                    if st.model_current.as_deref() != Some(cur) {
                        st.model_current = Some(cur.to_string());
                        em.model(cur);
                    }
                }
            }
            return;
        }
        if norm_method != "x.ai/session_notification" && norm_method != "x.ai/session/update" {
            return;
        }
        // Ignore notifications targeting other sessions (e.g. subagent / subagent_fork streams)
        // so they never pollute the primary session's context %, compaction state, or title.
        if let (Some(cur_sid), Some(msg_sid)) = (
            st.session_id.as_deref(),
            non_empty_str(&norm_params["sessionId"]),
        ) {
            if cur_sid != msg_sid {
                return;
            }
        }
        let u = &norm_params["update"];
        let kind = u["sessionUpdate"].as_str().unwrap_or("");
        match kind {
            "session_status" => {
                let cw = &u["context_window"];
                if let Some(pct) = cw["used_percentage"]
                    .as_f64()
                    .filter(|p| p.is_finite() && *p >= 0.0)
                {
                    em.context(pct.clamp(0.0, 100.0));
                } else if let (Some(used), Some(size)) = (
                    cw["context_tokens"].as_f64(),
                    cw["context_window_size"].as_f64().filter(|s| *s > 0.0),
                ) {
                    if used > 0.0 {
                        em.context((used / size * 100.0).clamp(0.0, 100.0));
                    }
                }
            }
            "response_completed" => {
                if st.loading || st.muted() {
                    return;
                }
                // Each `response_completed` carries single-call usage (uncached input + cached
                // input + output), representing live context-window occupancy for the latest call.
                let usage = &u["usage"];
                let used = usage["input_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(usage["cache_read_input_tokens"].as_u64().unwrap_or(0))
                    .saturating_add(usage["cache_creation_input_tokens"].as_u64().unwrap_or(0))
                    .saturating_add(usage["output_tokens"].as_u64().unwrap_or(0));
                if used > 0 {
                    if let Some(size) = self.current_context_window(st).filter(|&s| s > 0) {
                        em.context((used as f64 / size as f64 * 100.0).clamp(0.0, 100.0));
                    }
                }
            }
            "auto_compact_started" => {
                if st.loading || st.muted() {
                    return;
                }
                let trigger = if st.compact_manual { "manual" } else { "auto" };
                self.compact_trigger = Some(trigger.to_string());
                st.compacting = Some(crate::util::now_ms());
                em.event(EventBody::Compact {
                    phase: "start".into(),
                    trigger: Some(trigger.into()),
                    pre_tokens: u["tokens_used"].as_u64(),
                    post_tokens: None,
                    duration_ms: None,
                });
            }
            "auto_compact_completed" => {
                if st.loading || st.muted() {
                    return;
                }
                st.compacting = None;
                let trigger = self.compact_trigger.take().unwrap_or_else(|| {
                    if st.compact_manual {
                        "manual".into()
                    } else {
                        "auto".into()
                    }
                });
                st.compact_manual = false;
                crate::adapters::acp::rearm_post_compaction_notices(st, Some(spec), em);
                em.event(EventBody::Compact {
                    phase: "done".into(),
                    trigger: Some(trigger),
                    pre_tokens: u["tokens_before"].as_u64(),
                    post_tokens: u["tokens_after"].as_u64(),
                    duration_ms: u["elapsed_ms"].as_u64(),
                });
            }
            "auto_compact_failed" | "auto_compact_cancelled" => {
                if st.loading || st.muted() {
                    return;
                }
                st.compacting = None;
                let trigger = self.compact_trigger.take().unwrap_or_else(|| {
                    if st.compact_manual {
                        "manual".into()
                    } else {
                        "auto".into()
                    }
                });
                st.compact_manual = false;
                em.event(EventBody::Compact {
                    phase: "failed".into(),
                    trigger: Some(trigger),
                    pre_tokens: None,
                    post_tokens: None,
                    duration_ms: None,
                });
            }
            "session_summary_generated" => {
                if let Some(t) = non_empty_str(&u["session_summary"])
                    .or_else(|| non_empty_str(&u["title"]))
                    .or_else(|| non_empty_str(&u["summary"]))
                {
                    em.title_if_empty(t);
                }
            }
            _ => {}
        }
    }

    fn on_prompt_done_usage(
        &mut self,
        _st: &mut State,
        _spec: &StartSpec,
        em: &Emitter,
        r: &Value,
    ) {
        let usage = parse_grok_usage_object(&r["_meta"]["usage"])
            .or_else(|| parse_grok_usage_object(&r["usage"]));
        if let Some(usage) = usage {
            em.event(EventBody::Usage { usage });
        }
    }

    fn classify_command_skill(&self, cmd: &Value, cwd: &Path) -> Option<&'static str> {
        classify_grok_command_skill(cmd, cwd)
    }

    fn format_auth_error(&self, _st: &State, spec: &StartSpec, raw: &str) -> String {
        let scrubbed = crate::acp_agents::scrub_secrets(raw, &spec.env);
        if is_grok_auth_error(&scrubbed) {
            format!(
                "Grok is not signed in or credentials expired. Sign in via Account Manager, run `{}` in a terminal, or configure XAI_API_KEY. ({scrubbed})",
                self.login_command()
            )
        } else {
            scrubbed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::acp::handle_with_dialect;
    use crate::hub::test_emitter;
    use std::path::PathBuf;
    use yi_proto::{AgentId, SessionMode, ToolKind};

    fn test_spec() -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin(super::super::ID)),
            tool: ToolKind::Acp,
            mode: SessionMode::Structured,
            cwd: PathBuf::from("/workspace"),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: Some("grok-4".into()),
            effort: Some("high".into()),
            model_config_options: vec![],
            permission_mode: "auto".into(),
            command: None,
            program: PathBuf::from("grok"),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: None,
            system_notice: false,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 120,
            rows: 40,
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
            display_name: "Grok".into(),
            sample_process_tree: false,
        }
    }

    #[test]
    fn parse_grok_usage_subtracts_cached_tokens_and_gates_partial_cost() {
        let u = parse_grok_usage_object(&json!({
            "inputTokens": 1000,
            "outputTokens": 250,
            "cachedReadTokens": 600,
            "cacheCreationTokens": 100,
            "reasoningTokens": 120,
            "totalTokens": 1250,
            "costUsdTicks": 250_000_000i64,
            "costIsPartial": false,
            "usageIsIncomplete": false
        }))
        .unwrap();
        assert_eq!(u.input_tokens, 300);
        assert_eq!(u.output_tokens, 250);
        assert_eq!(u.cache_read_tokens, 600);
        assert_eq!(u.cache_write_tokens, 100);
        assert!((u.cost_usd - 0.025).abs() < 1e-9);

        let partial = parse_grok_usage_object(&json!({
            "inputTokens": 500,
            "outputTokens": 100,
            "costUsdTicks": 100_000_000i64,
            "costIsPartial": true
        }))
        .unwrap();
        assert_eq!(partial.cost_usd, 0.0);
    }

    #[test]
    fn unwrap_xai_ext_handles_direct_and_wrapped_envelopes() {
        let direct_p = json!({"sessionId": "s1", "questions": []});
        let (m1, p1) = unwrap_xai_ext("_x.ai/ask_user_question", &direct_p);
        assert_eq!(m1, "x.ai/ask_user_question");
        assert_eq!(p1["sessionId"], "s1");

        let wrapped_p = json!({
            "method": "x.ai/session_notification",
            "params": {"sessionId": "s2", "update": {"sessionUpdate": "session_status"}}
        });
        let (m2, p2) = unwrap_xai_ext("_x.ai/session_notification", &wrapped_p);
        assert_eq!(m2, "x.ai/session_notification");
        assert_eq!(p2["sessionId"], "s2");
    }

    #[test]
    fn classify_grok_command_skill_maps_scopes_and_workflows() {
        let cwd = Path::new("/repo");
        assert_eq!(
            classify_grok_command_skill(&json!({"name": "compact", "description": "Compact"}), cwd),
            None
        );
        assert_eq!(
            classify_grok_command_skill(
                &json!({"name": "deploy", "_meta": {"scope": "repo"}}),
                cwd
            ),
            Some("repo")
        );
        assert_eq!(
            classify_grok_command_skill(
                &json!({"name": "helper", "_meta": {"scope": "user"}}),
                cwd
            ),
            Some("user")
        );
        assert_eq!(
            classify_grok_command_skill(
                &json!({"name": "review", "_meta": {"scope": "bundled"}}),
                cwd
            ),
            Some("system")
        );
        assert_eq!(
            classify_grok_command_skill(
                &json!({"name": "wf-proj", "_meta": {"workflowSource": "project"}}),
                cwd
            ),
            Some("repo")
        );
        assert_eq!(
            classify_grok_command_skill(
                &json!({"name": "wf-user", "_meta": {"workflowSource": "user"}}),
                cwd
            ),
            Some("user")
        );
        assert_eq!(
            classify_grok_command_skill(
                &json!({"name": "wf-path-repo", "_meta": {"workflowPath": "/repo/.grok/workflows/lint.md"}}),
                cwd
            ),
            Some("repo")
        );
        assert_eq!(
            classify_grok_command_skill(
                &json!({"name": "wf-path-home", "_meta": {"workflowPath": "/home/me/.grok/workflows/daily.md"}}),
                cwd
            ),
            Some("user")
        );
    }

    #[test]
    fn open_session_injects_meta_and_mode_sync_emits_yolo_notification() {
        let spec = test_spec();
        let (_hub, em, _rx) = test_emitter();
        let mut st = State::default();
        st.perm = spec.permission_mode.clone();
        let mut dialect = GrokDialect::new();
        dialect.init_state(&mut st, &spec);
        let req = dialect.open_session_request(&mut st, &spec, &em);
        assert_eq!(req["method"], "session/new");
        assert_eq!(req["params"]["_meta"]["autoMode"], true);
        assert_eq!(req["params"]["_meta"]["modelId"], "grok-4");
        assert_eq!(req["params"]["_meta"]["reasoningEffort"], "high");

        st.session_id = Some("sess-1".into());
        // Already synced with auto mode -> no duplicate notification.
        assert!(dialect.drain_outbound(&mut st).is_empty());

        // Switching to bypass emits `_x.ai/yolo_mode_changed`.
        st.perm = "bypass".into();
        let out = dialect.drain_outbound(&mut st);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["method"], "_x.ai/yolo_mode_changed");
        assert_eq!(out[0]["params"]["yolo_mode"], true);
        assert_eq!(out[0]["params"]["auto_mode"], false);
        assert_eq!(out[0]["params"]["permission_mode"], "always-approve");
    }

    #[test]
    fn exiting_plan_mode_restores_pre_plan_permission_and_syncs_flags() {
        let spec = test_spec();
        let (_hub, em, _rx) = test_emitter();
        let mut st = State::default();
        st.perm = "auto".into();
        st.session_id = Some("sess-1".into());
        let mut dialect = GrokDialect::new();
        dialect.init_state(&mut st, &spec);
        let _ = dialect.drain_outbound(&mut st);

        // User enters plan mode from auto.
        st.perm = "plan".into();
        let plan_sync = dialect.drain_outbound(&mut st);
        assert_eq!(plan_sync.len(), 1);
        assert_eq!(plan_sync[0]["params"]["auto_mode"], false);

        // Grok exits plan mode by pushing `current_mode_update: default`.
        let mode_update = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
                "update": { "sessionUpdate": "current_mode_update", "currentModeId": "default" }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &mode_update, &em, &mut dialect).unwrap();
        assert_eq!(st.perm, "auto");
        let restored = dialect.drain_outbound(&mut st);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0]["params"]["auto_mode"], true);
    }

    #[test]
    fn ask_user_question_and_exit_plan_mode_flush_buffered_text_and_interrupt() {
        let spec = test_spec();
        let (hub, em, _rx) = test_emitter();
        let mut st = State::default();
        st.session_id = Some("sess-1".into());
        let mut dialect = GrokDialect::new();

        // Buffer assistant text first; custom reverse request must flush it before PermissionRequest.
        let chunk = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Need one quick answer:" }
                }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &chunk, &em, &mut dialect).unwrap();

        let frame = json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "_x.ai/ask_user_question",
            "params": {
                "sessionId": "sess-1",
                "toolCallId": "tc-1",
                "questions": [{
                    "question": "Pick database?",
                    "header": "Database",
                    "options": [
                        {"label": "SQLite", "description": "Embedded"},
                        {"label": "Postgres", "description": "Server"}
                    ],
                    "multiSelect": false
                }]
            }
        });
        let immediate = handle_with_dialect(&mut st, &spec, &frame, &em, &mut dialect).unwrap();
        assert!(immediate.is_empty());
        assert!(dialect.has_open_interactions());

        let events = hub.store.events_since("s", 0, 100).unwrap();
        let text_idx = events
            .iter()
            .position(|ev| matches!(&ev.body, EventBody::AssistantText { text, .. } if text == "Need one quick answer:"))
            .expect("buffered assistant text flushed");
        let (perm_idx, rid) = events
            .iter()
            .enumerate()
            .find_map(|(i, ev)| match &ev.body {
                EventBody::PermissionRequest {
                    request_id,
                    questions,
                    ..
                } => {
                    assert_eq!(questions.len(), 1);
                    assert_eq!(questions[0].options.len(), 2);
                    Some((i, request_id.clone()))
                }
                _ => None,
            })
            .expect("permission request event persisted");
        assert!(text_idx < perm_idx, "assistant text must precede PermissionRequest");

        let reply = dialect
            .resolve_custom_interaction(
                &rid,
                yi_proto::QUESTION_ANSWER,
                &[QuestionAnswer {
                    question_id: "q0".into(),
                    selected: vec!["SQLite".into()],
                    text: String::new(),
                }],
                &em,
            )
            .expect("custom interaction reply");
        assert_eq!(reply["id"], 77);
        assert_eq!(reply["result"]["outcome"], "accepted");
        assert_eq!(
            reply["result"]["answers"]["Pick database?"],
            json!(["SQLite"])
        );
        assert!(!dialect.has_open_interactions());

        // Interrupt while an exit_plan_mode interaction is open reports had_active_state = true.
        let plan_req = json!({
            "jsonrpc": "2.0",
            "id": 88,
            "method": "_x.ai/exit_plan_mode",
            "params": { "sessionId": "sess-1", "toolCallId": "tc-plan" }
        });
        let _ = handle_with_dialect(&mut st, &spec, &plan_req, &em, &mut dialect).unwrap();
        let effect = dialect.on_interrupt_prepare(&mut st, &em);
        assert!(effect.had_active_state);
        assert_eq!(effect.outbound.len(), 1);
        assert_eq!(effect.outbound[0]["id"], 88);
        assert_eq!(effect.outbound[0]["result"]["outcome"], "cancelled");
    }

    #[test]
    fn missing_session_fallback_rearms_system_memory_and_handoff_notices() {
        let mut spec = test_spec();
        spec.resume = Some("deleted-session".into());
        spec.system_prompt = Some("Be terse.".into());
        spec.memory_prompt = Some("<yi-memory>remember</yi-memory>".into());
        spec.account_handoff = Some("prior summary".into());
        let (_hub, em, _rx) = test_emitter();

        // Case 1: `session/load` returns "Path not found."
        let mut st = State::default();
        st.perm = spec.permission_mode.clone();
        st.memory_enabled = true;
        let mut dialect = GrokDialect::new();
        dialect.init_state(&mut st, &spec);
        let load_req = dialect.open_session_request(&mut st, &spec, &em);
        assert_eq!(load_req["method"], "session/load");
        let load_id = load_req["id"].as_u64().unwrap();

        let err_frame = json!({
            "jsonrpc": "2.0",
            "id": load_id,
            "error": { "code": -32603, "message": "Path not found.", "data": {"code": "FS_NOT_FOUND"} }
        });
        let out = handle_with_dialect(&mut st, &spec, &err_frame, &em, &mut dialect).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["method"], "session/new");
        assert_eq!(out[0]["params"]["_meta"]["autoMode"], true);
        assert_eq!(out[0]["params"]["_meta"]["modelId"], "grok-4");
        assert!(!st.resumed);
        assert!(!st.loading);
        assert!(st.system_notice.as_deref().is_some_and(|s| s.contains("Be terse.")));
        assert!(
            st.memory_notice
                .as_deref()
                .is_some_and(|s| s.contains("<system-reminder>") && s.contains("<yi-memory")),
            "expected re-armed memory_notice, got: {:?}",
            st.memory_notice
        );
        assert_eq!(st.account_handoff.as_deref(), Some("prior summary"));

        // Case 2: `session/resume` returns "Path not found."
        let mut st2 = State::default();
        st2.perm = spec.permission_mode.clone();
        st2.can_resume = true;
        st2.memory_enabled = true;
        let mut dialect2 = GrokDialect::new();
        dialect2.init_state(&mut st2, &spec);
        let resume_req = dialect2.open_session_request(&mut st2, &spec, &em);
        assert_eq!(resume_req["method"], "session/resume");
        let resume_id = resume_req["id"].as_u64().unwrap();
        let err_frame2 = json!({
            "jsonrpc": "2.0",
            "id": resume_id,
            "error": { "code": -32603, "message": "Path not found." }
        });
        let out2 = handle_with_dialect(&mut st2, &spec, &err_frame2, &em, &mut dialect2).unwrap();
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0]["method"], "session/new");
        assert!(st2.system_notice.is_some());
        assert!(st2.memory_notice.is_some());
        assert_eq!(st2.account_handoff.as_deref(), Some("prior summary"));
    }

    #[test]
    fn custom_notifications_handle_session_summary_and_compaction_state_machine() {
        let mut spec = test_spec();
        spec.memory_prompt = Some("<yi-memory>L0</yi-memory>".into());
        let (hub, em, _rx) = test_emitter();
        let mut st = State::default();
        st.session_id = Some("sess-1".into());
        st.memory_enabled = true;
        let mut dialect = GrokDialect::new();

        // 1) Replay during `st.loading == true` must NOT emit Compact or leave st.compacting set.
        st.loading = true;
        let replay_start = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "sess-1",
                "update": { "sessionUpdate": "auto_compact_started", "tokens_used": 90000 }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &replay_start, &em, &mut dialect).unwrap();
        assert!(st.compacting.is_none());
        assert!(hub.store.events_since("s", 0, 50).unwrap().is_empty());

        // 2) Live auto compaction completes and re-arms memory_notice.
        st.loading = false;
        let _ = handle_with_dialect(&mut st, &spec, &replay_start, &em, &mut dialect).unwrap();
        assert!(st.compacting.is_some());
        let done = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "auto_compact_completed",
                    "tokens_before": 90000,
                    "tokens_after": 12000,
                    "elapsed_ms": 1400
                }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &done, &em, &mut dialect).unwrap();
        assert!(st.compacting.is_none());
        assert!(
            st.memory_notice
                .as_deref()
                .is_some_and(|s| s.contains("<system-reminder>") && s.contains("<yi-memory")),
            "expected re-armed memory_notice after compaction, got: {:?}",
            st.memory_notice
        );

        // 3) Manual compaction failure emits phase="failed" with trigger="manual".
        st.compact_manual = true;
        let _ = handle_with_dialect(&mut st, &spec, &replay_start, &em, &mut dialect).unwrap();
        let failed = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "sess-1",
                "update": { "sessionUpdate": "auto_compact_failed" }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &failed, &em, &mut dialect).unwrap();
        assert!(st.compacting.is_none());
        assert!(!st.compact_manual);

        // 4) Upstream `session_summary_generated` uses `session_summary`.
        let summary_ev = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "session_summary_generated",
                    "session_summary": "Fix Grok billing proxy"
                }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &summary_ev, &em, &mut dialect).unwrap();
        let title = hub
            .store
            .load_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "s")
            .unwrap()
            .title;
        assert_eq!(title, "Fix Grok billing proxy");

        let evs = hub.store.events_since("s", 0, 50).unwrap();
        let compacts: Vec<_> = evs
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Compact { phase, trigger, .. } => Some((phase, trigger)),
                _ => None,
            })
            .collect();
        assert_eq!(
            compacts,
            vec![
                ("start".into(), Some("auto".into())),
                ("done".into(), Some("auto".into())),
                ("start".into(), Some("manual".into())),
                ("failed".into(), Some("manual".into())),
            ]
        );
    }

    #[test]
    fn tool_call_and_permission_resolve_xai_meta_tool_name_and_raw_output() {
        let spec = test_spec();
        let (hub, em, _rx) = test_emitter();
        let mut st = State::default();
        st.session_id = Some("sess-1".into());
        st.perm = "default".into();
        let mut dialect = GrokDialect::new();

        let tc = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-bash",
                    "kind": "other",
                    "title": "Run cargo test",
                    "_meta": { "x.ai/tool": { "name": "bash", "label": "Bash" } },
                    "rawInput": { "command": "cargo test" }
                }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &tc, &em, &mut dialect).unwrap();

        let perm = json!({
            "jsonrpc": "2.0",
            "id": 91,
            "method": "session/request_permission",
            "params": {
                "sessionId": "sess-1",
                "toolCall": {
                    "toolCallId": "tc-write",
                    "kind": "other",
                    "title": "Write file",
                    "_meta": { "x.ai/tool": { "name": "write_file" } },
                    "rawInput": { "path": "foo.rs" }
                },
                "options": [{ "optionId": "allow", "name": "Allow", "kind": "allow_once" }]
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &perm, &em, &mut dialect).unwrap();

        let tc_done = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-bash",
                    "status": "completed",
                    "rawOutput": { "stdout": "test result: ok", "stderr": "1 warning" }
                }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &tc_done, &em, &mut dialect).unwrap();

        let evs = hub.store.events_since("s", 0, 50).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, name, .. } if id == "tc-bash" && name == "bash")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::PermissionRequest { tool_name, .. } if tool_name == "write_file")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "tc-bash" && output == "test result: ok\n1 warning" && !is_error)));
    }

    #[test]
    fn response_completed_updates_context_percent_from_model_context_window() {
        let spec = test_spec();
        let (hub, em, _rx) = test_emitter();
        let mut st = State::default();
        st.session_id = Some("sess-1".into());
        st.model_current = Some("grok-4.7".into());
        let mut dialect = GrokDialect::new();

        // Populate `totalContextTokens` from real `_x.ai/models/update` payload.
        let models_update = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/models/update",
            "params": {
                "currentModelId": "grok-4.7",
                "availableModels": [{
                    "modelId": "grok-4.7",
                    "name": "Grok 4.7",
                    "_meta": { "totalContextTokens": 256000 }
                }]
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &models_update, &em, &mut dialect).unwrap();

        // Real `response_completed` notification captured from grok 1.0.116.
        let resp_done = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "response_completed",
                    "usage": {
                        "input_tokens": 14154,
                        "output_tokens": 33,
                        "cache_read_input_tokens": 1664,
                        "cache_creation_input_tokens": 0,
                        "reasoning_tokens": 32
                    }
                }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &resp_done, &em, &mut dialect).unwrap();

        let pct = hub
            .store
            .load_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "s")
            .unwrap()
            .context_percent
            .expect("context_percent recorded");
        // (14154 + 1664 + 33) / 256000 * 100 = 6.191796875%
        assert!((pct - 6.191796875).abs() < 0.05, "unexpected pct={pct}");

        // Subagent `response_completed` with a different sessionId must be ignored.
        let subagent_done = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "subagent-sess-99",
                "update": {
                    "sessionUpdate": "response_completed",
                    "usage": {
                        "input_tokens": 500,
                        "output_tokens": 10,
                        "cache_read_input_tokens": 0,
                        "cache_creation_input_tokens": 0
                    }
                }
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &subagent_done, &em, &mut dialect).unwrap();
        let pct_after_sub = hub
            .store
            .load_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "s")
            .unwrap()
            .context_percent
            .unwrap();
        assert!((pct_after_sub - pct).abs() < 1e-6);

        // Switching via `_x.ai/models/update` updates `st.model_current` and uses the new denominator.
        let switch_update = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/models/update",
            "params": {
                "currentModelId": "grok-4.6",
                "availableModels": [
                    { "modelId": "grok-4.7", "_meta": { "totalContextTokens": 256000 } },
                    { "modelId": "grok-4.6", "_meta": { "totalContextTokens": 500000 } }
                ]
            }
        });
        let _ = handle_with_dialect(&mut st, &spec, &switch_update, &em, &mut dialect).unwrap();
        assert_eq!(st.model_current.as_deref(), Some("grok-4.6"));
        let _ = handle_with_dialect(&mut st, &spec, &resp_done, &em, &mut dialect).unwrap();
        let pct_switched = hub
            .store
            .load_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "s")
            .unwrap()
            .context_percent
            .unwrap();
        // (14154 + 1664 + 33) / 500000 * 100 = 3.1702%
        assert!((pct_switched - 3.1702).abs() < 0.05, "unexpected pct_switched={pct_switched}");

        // Switching to a model with unknown context window must not silently fall back to an older model.
        st.model_current = Some("grok-unknown".into());
        assert_eq!(dialect.current_context_window(&st), None);
    }

    #[test]
    fn config_option_update_preserves_effort_tracker_model_change_reset() {
        let (_hub, em, _rx) = test_emitter();
        let mut st = State::default();
        st.session_id = Some("sess-1".into());
        st.model_current = Some("grok-4.7".into());
        let mut dialect = GrokDialect::new();

        // Seed initial effort options for grok-4.7 (default high) and simulate a clamped target.
        let init_cfg = json!({
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "grok-4.7",
                    "options": [{"value": "grok-4.7"}, {"value": "grok-4.5"}]
                },
                {
                    "id": "reasoning_effort",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [{"value": "xhigh"}, {"value": "high"}, {"value": "low"}]
                }
            ]
        });
        dialect.on_config_option_update(&mut st, &em, &init_cfg);
        dialect.effort.clamped_target = Some("xhigh".into());
        assert_eq!(dialect.effort.initial_default.as_deref(), Some("high"));

        // Model switches via config_option_update: AcpEffortTracker must see model_changed == true,
        // reset initial_default & clamped_target, and update both st.model_current and active_model_id.
        let switched_cfg = json!({
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "grok-4.5",
                    "options": [{"value": "grok-4.7"}, {"value": "grok-4.5"}]
                },
                {
                    "id": "reasoning_effort",
                    "category": "thought_level",
                    "currentValue": "medium",
                    "options": [{"value": "high"}, {"value": "medium"}, {"value": "low"}]
                }
            ]
        });
        dialect.on_config_option_update(&mut st, &em, &switched_cfg);
        assert_eq!(st.model_current.as_deref(), Some("grok-4.5"));
        assert_eq!(dialect.active_model_id.as_deref(), Some("grok-4.5"));
        assert_eq!(dialect.effort.initial_default.as_deref(), Some("medium"));
        assert!(dialect.effort.clamped_target.is_none());
    }

    #[test]
    fn compaction_and_missing_session_fallback_rearm_client_mcp_notice() {
        let inst = "Use yi_notes for user-facing artifacts.";
        let mut spec = test_spec();
        spec.resume = Some("missing-grok-sess".into());
        spec.memory_prompt = Some("<yi-memory>grok-memo</yi-memory>".into());
        spec.client_mcp_instructions = Some(inst.into());
        let (_hub, em, _rx) = test_emitter();

        // 1) Missing session on session/load fallback re-arms client_mcp_notice
        let mut st = State::default();
        st.perm = spec.permission_mode.clone();
        st.memory_enabled = true;
        let mut dialect = GrokDialect::new();
        dialect.init_state(&mut st, &spec);
        let load_req = dialect.open_session_request(&mut st, &spec, &em);
        let load_err = json!({
            "jsonrpc": "2.0",
            "id": load_req["id"],
            "error": { "code": -32603, "message": "Path not found." }
        });
        let out = handle_with_dialect(&mut st, &spec, &load_err, &em, &mut dialect).unwrap();
        assert_eq!(out[0]["method"], "session/new");
        assert!(
            st.client_mcp_notice
                .as_deref()
                .is_some_and(|s| s.contains("<system-reminder>") && s.contains(inst)),
            "session/load fallback must re-arm client_mcp_notice: {:?}",
            st.client_mcp_notice
        );

        // 2) Missing session on session/resume fallback re-arms client_mcp_notice
        let mut st2 = State::default();
        st2.perm = spec.permission_mode.clone();
        st2.can_resume = true;
        st2.memory_enabled = true;
        let mut dialect2 = GrokDialect::new();
        dialect2.init_state(&mut st2, &spec);
        let resume_req = dialect2.open_session_request(&mut st2, &spec, &em);
        let resume_err = json!({
            "jsonrpc": "2.0",
            "id": resume_req["id"],
            "error": { "code": -32603, "message": "Path not found." }
        });
        let out2 = handle_with_dialect(&mut st2, &spec, &resume_err, &em, &mut dialect2).unwrap();
        assert_eq!(out2[0]["method"], "session/new");
        assert!(
            st2.client_mcp_notice
                .as_deref()
                .is_some_and(|s| s.contains("<system-reminder>") && s.contains(inst)),
            "session/resume fallback must re-arm client_mcp_notice: {:?}",
            st2.client_mcp_notice
        );

        // 3) Live auto_compact_completed re-arms client_mcp_notice; auto_compact_failed does not
        st2.session_id = Some("grok-live".into());
        st2.loading = false;
        st2.client_mcp_notice = None;
        let failed = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "grok-live",
                "update": { "sessionUpdate": "auto_compact_failed" }
            }
        });
        let _ = handle_with_dialect(&mut st2, &spec, &failed, &em, &mut dialect2).unwrap();
        assert!(st2.client_mcp_notice.is_none());

        let done = json!({
            "jsonrpc": "2.0",
            "method": "_x.ai/session_notification",
            "params": {
                "sessionId": "grok-live",
                "update": {
                    "sessionUpdate": "auto_compact_completed",
                    "tokens_before": 80000,
                    "tokens_after": 10000,
                    "elapsed_ms": 900
                }
            }
        });
        let _ = handle_with_dialect(&mut st2, &spec, &done, &em, &mut dialect2).unwrap();
        assert!(
            st2.client_mcp_notice
                .as_deref()
                .is_some_and(|s| s.contains("<system-reminder>") && s.contains(inst)),
            "auto_compact_completed must re-arm client_mcp_notice: {:?}",
            st2.client_mcp_notice
        );
    }
}
