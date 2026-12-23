//! Devin CLI ACP protocol dialect (`devin acp --process-model in-process`).

use crate::adapters::acp::{
    config_model_option, is_auth_error, prompt_usage, set_model_with_dialect, AcpDialect, Pending,
    State,
};
use crate::adapters::StartSpec;
use crate::agents::common::acp_effort::AcpEffortTracker;
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use yi_proto::{ErrorDetail, EventBody, Usage};

const STARTUP_STDOUT_CAP: usize = 20;

fn is_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn is_cross_platform_absolute(s: &str) -> bool {
    if s.starts_with('/') || s.starts_with('\\') {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

/// Strip Windows verbatim prefixes (`\\?\`, `\\?\UNC\`) and return `(cleaned, is_unc, is_win)`.
fn strip_win_verbatim(raw: &str) -> (String, bool, bool) {
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return (format!("//{rest}"), true, true);
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let is_unc = rest.starts_with(r"\\");
        return (rest.to_string(), is_unc, true);
    }
    let is_unc = (raw.starts_with(r"\\") && !raw.starts_with(r"\\\"))
        || (cfg!(windows) && raw.starts_with("//") && !raw.starts_with("///"));
    let is_win = cfg!(windows) || is_unc || is_windows_drive_prefix(raw);
    (raw.to_string(), is_unc, is_win)
}

/// Cross-platform lexical path normalization:
/// - Preserves root `/`, Windows drive `x:`, or UNC `//server/share`.
/// - Converts `\` to `/`, collapses empty segments and `.`, and pops `..` without crossing
///   past the root, drive letter, or UNC share.
/// - Applies ASCII lowercasing when `is_win` (Windows host or Windows drive/UNC syntax).
fn lexical_normalize_str(raw: &str) -> String {
    let (stripped, is_unc, is_win) = strip_win_verbatim(raw);
    let slashed = stripped.replace('\\', "/");

    let mut stack: Vec<String> = Vec::new();
    if is_unc {
        let mut parts = slashed
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty());
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let prefix = if share.is_empty() {
            format!("//{}", server.to_ascii_lowercase())
        } else {
            format!(
                "//{}/{}",
                server.to_ascii_lowercase(),
                share.to_ascii_lowercase()
            )
        };
        for seg in parts {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                other => stack.push(other.to_ascii_lowercase()),
            }
        }
        return if stack.is_empty() {
            prefix
        } else {
            format!("{prefix}/{}", stack.join("/"))
        };
    }

    if is_windows_drive_prefix(&slashed) {
        let drive = format!("{}:", slashed.as_bytes()[0].to_ascii_lowercase() as char);
        let rest = &slashed[2..];
        for seg in rest.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                other => stack.push(other.to_ascii_lowercase()),
            }
        }
        return if stack.is_empty() {
            drive
        } else {
            format!("{drive}/{}", stack.join("/"))
        };
    }

    if slashed.starts_with('/') {
        for seg in slashed.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                other => stack.push(if is_win {
                    other.to_ascii_lowercase()
                } else {
                    other.to_string()
                }),
            }
        }
        return if stack.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", stack.join("/"))
        };
    }

    for seg in slashed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(stack.last().map(String::as_str), Some(last) if last != "..") {
                    stack.pop();
                } else {
                    stack.push("..".to_string());
                }
            }
            other => stack.push(if is_win {
                other.to_ascii_lowercase()
            } else {
                other.to_string()
            }),
        }
    }
    stack.join("/")
}

fn canonicalize_best_effort(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    // Lexically normalize first so non-existent intermediate segments and `..` cannot
    // cause `Path::file_name()` to terminate early or leave unresolved `..` segments.
    let lex = lexical_normalize_str(&p.to_string_lossy());
    // On Windows a bare `x:` refers to that drive's current working directory, not its root;
    // append `/` before passing to `std::fs::canonicalize`.
    let cleaned = if lex.len() == 2 && is_windows_drive_prefix(&lex) {
        PathBuf::from(format!("{lex}/"))
    } else {
        PathBuf::from(&lex)
    };
    if let Ok(c) = std::fs::canonicalize(&cleaned) {
        return c;
    }
    let mut cur = cleaned.as_path();
    let mut suffix: Vec<&std::ffi::OsStr> = Vec::new();
    while let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) {
        if parent.as_os_str().is_empty() {
            break;
        }
        suffix.push(name);
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    cleaned
}

fn normalize_path_for_prefix(p: &Path) -> String {
    let resolved = canonicalize_best_effort(p);
    lexical_normalize_str(&resolved.to_string_lossy())
}

fn path_is_within(child: &str, parent: &str) -> bool {
    if parent.is_empty() {
        return false;
    }
    if parent == "/" {
        return child.starts_with('/');
    }
    child == parent
        || (child.starts_with(parent) && child.as_bytes().get(parent.len()) == Some(&b'/'))
}

/// Classify a Devin ACP `available_commands_update` entry using its `_meta` fields:
/// - `_meta["cognition.ai/category"]` not matching `"skills"` (trimmed, ASCII case-insensitive)
///   -> built-in slash command (`None`), cached.
/// - `_meta["cognition.ai/category"]` matching `"skills"` without a non-empty `cognition.ai/sourcePath`
///   -> bundled Devin system skill (`Some("system")`), cached.
/// - `_meta["cognition.ai/category"]` matching `"skills"` with a non-empty `cognition.ai/sourcePath`
///   -> relative paths resolve against `cwd`, paths are lexically & canonically normalized, and
///   entries under a repo ancestor of `cwd` (excluding `host_home` and home-containing ancestors
///   for skills inside `host_home`) classify as `Some("repo")`, else `Some("user")`; both are
///   excluded from the persistent agent-wide cold cache.
pub(crate) fn classify_devin_command_skill_with_home(
    cmd: &Value,
    cwd: &Path,
    host_home: &Path,
) -> Option<&'static str> {
    let meta = &cmd["_meta"];
    if !meta["cognition.ai/category"]
        .as_str()
        .is_some_and(|c| c.trim().eq_ignore_ascii_case("skills"))
    {
        return None;
    }
    let Some(raw_src) = meta["cognition.ai/sourcePath"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Some("system");
    };
    let src_path = if let Some(rest) = raw_src
        .strip_prefix("~/")
        .or_else(|| raw_src.strip_prefix(r"~\"))
    {
        host_home.join(rest)
    } else if raw_src == "~" {
        host_home.to_path_buf()
    } else if is_cross_platform_absolute(raw_src) {
        PathBuf::from(raw_src)
    } else {
        cwd.join(raw_src)
    };
    let src_norm = normalize_path_for_prefix(&src_path);
    let home_norm = normalize_path_for_prefix(host_home);
    let in_repo = crate::skills::repo_ancestors_excluding_home(cwd, host_home)
        .into_iter()
        .map(|anc| normalize_path_for_prefix(&anc))
        .filter(|anc_norm| {
            if anc_norm == &home_norm {
                return false;
            }
            // When an ancestor covers `host_home` (e.g. cwd is `/`, `/home`, `C:\`, `C:\Users`),
            // any skill under `host_home` remains a user-global skill rather than a repo skill.
            !(path_is_within(&home_norm, anc_norm) && path_is_within(&src_norm, &home_norm))
        })
        .any(|anc_norm| path_is_within(&src_norm, &anc_norm));
    Some(if in_repo { "repo" } else { "user" })
}

pub(crate) fn classify_devin_command_skill(cmd: &Value, cwd: &Path) -> Option<&'static str> {
    classify_devin_command_skill_with_home(cmd, cwd, &crate::paths::home())
}

pub struct DevinDialect {
    http_mcp_ok: bool,
    http_mcp_warned: bool,
    model_config_id: Option<String>,
    model_fallback_tried: bool,
    effort: AcpEffortTracker,
    seen_cost_usd: f64,
    turn_cost_usd: f64,
    turn_credits: f64,
    startup_stdout_tail: VecDeque<String>,
}

impl Default for DevinDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl DevinDialect {
    pub fn new() -> Self {
        Self {
            http_mcp_ok: false,
            http_mcp_warned: false,
            model_config_id: None,
            model_fallback_tried: false,
            effort: AcpEffortTracker::new("thought_level"),
            seen_cost_usd: 0.0,
            turn_cost_usd: 0.0,
            turn_credits: 0.0,
            startup_stdout_tail: VecDeque::new(),
        }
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

    fn take_prompt_usage(&mut self, r: &Value) -> Option<Usage> {
        let cost_usd = std::mem::take(&mut self.turn_cost_usd);
        let credits = std::mem::take(&mut self.turn_credits);
        let mut usage = prompt_usage(&r["usage"]).unwrap_or_default();
        if cost_usd > 0.0 {
            usage.cost_usd += cost_usd;
        }
        if credits > 0.0 {
            usage.credits += credits;
        }
        let any = usage.input_tokens
            + usage.output_tokens
            + usage.cache_read_tokens
            + usage.cache_write_tokens
            > 0
            || usage.cost_usd > 0.0
            || usage.credits > 0.0;
        any.then_some(usage)
    }
}

impl AcpDialect for DevinDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn acp_arg(&self) -> &'static str {
        "acp"
    }

    fn probe_args(&self) -> Vec<String> {
        vec![
            "acp".into(),
            "--process-model".into(),
            "in-process".into(),
        ]
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "Devin"
    }

    fn login_command(&self) -> &'static str {
        "devin auth login --force-manual-token-flow --process-model in-process"
    }

    fn init_state(&mut self, st: &mut State, spec: &StartSpec) {
        st.native_modes = true;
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

    fn on_init_result(&mut self, _st: &mut State, _r: &Value, http_mcp_ok: bool) {
        self.http_mcp_ok = http_mcp_ok;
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
                    .param("name", "Devin")
                    .param("servers", list.clone()),
                format!(
                    "Devin does not advertise HTTP MCP support; skipped HTTP MCP server(s): {list}"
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
        match &spec.resume {
            Some(sid) if !spec.replay && st.can_resume => {
                crate::adapters::acp::resume_session(st, spec, mcp, sid)
            }
            Some(sid) => crate::adapters::acp::load_session(st, spec, mcp, sid),
            None => crate::adapters::acp::new_session(st, spec, mcp),
        }
    }

    /// Devin v3000.17.20 ACP modes: `accept-edits`, `smart`, `ask`, `plan`, `bypass`.
    /// There is no `normal` mode; keep Yi Console `default` mapped onto `accept-edits` while
    /// preserving `default` on unmap so edit approvals are never silently auto-approved.
    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        match perm {
            "" | "default" | "acceptEdits" => "accept-edits",
            "auto" => "smart",
            "plan" => "plan",
            "bypass" => "bypass",
            other => other,
        }
    }

    fn unmap_native_mode<'a>(&'a self, mode_id: &'a str, cur_perm: &str) -> &'a str {
        match mode_id {
            "accept-edits" => {
                if cur_perm == "default" {
                    "default"
                } else {
                    "acceptEdits"
                }
            }
            "smart" => "auto",
            "plan" => "plan",
            "bypass" => "bypass",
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
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        self.effort.next_outbound(st).into_iter().collect()
    }

    fn on_session_ready_usage(&mut self, _st: &mut State, em: &Emitter, is_new: bool) {
        if is_new {
            self.seen_cost_usd = 0.0;
        } else {
            self.seen_cost_usd = self.seen_cost_usd.max(em.session_cost_usd());
        }
        self.turn_cost_usd = 0.0;
        self.turn_credits = 0.0;
    }

    fn on_usage_update(&mut self, st: &State, u: &Value, _used: Option<f64>) {
        let Some(amount) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) else {
            return;
        };
        let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
        if st.loading {
            if currency.eq_ignore_ascii_case("usd") {
                self.seen_cost_usd = self.seen_cost_usd.max(amount);
            }
            return;
        }
        if currency.eq_ignore_ascii_case("usd") {
            let delta = if amount >= self.seen_cost_usd {
                amount - self.seen_cost_usd
            } else {
                amount
            };
            self.seen_cost_usd = amount;
            if delta > 0.0 {
                self.turn_cost_usd += delta;
            }
        } else if currency.is_empty()
            || currency.eq_ignore_ascii_case("credit")
            || currency.eq_ignore_ascii_case("credits")
        {
            self.turn_credits += amount;
        }
    }

    fn on_concurrent_prompt_error(&mut self, _st: &mut State) {
        let _ = self.take_prompt_usage(&Value::Null);
    }

    fn on_prompt_error(&mut self, _st: &mut State, em: &Emitter, _out: &mut Vec<Value>) {
        if let Some(usage) = self.take_prompt_usage(&Value::Null) {
            em.event(EventBody::Usage { usage });
        }
    }

    fn on_concurrent_prompt_done(&mut self, _st: &mut State, em: &Emitter, r: &Value) {
        if let Some(usage) = self.take_prompt_usage(r) {
            em.event(EventBody::Usage { usage });
        }
    }

    fn on_prompt_done_usage(&mut self, _st: &mut State, _spec: &StartSpec, em: &Emitter, r: &Value) {
        if let Some(usage) = self.take_prompt_usage(r) {
            em.event(EventBody::Usage { usage });
        }
    }

    fn classify_command_skill(&self, cmd: &Value, cwd: &Path) -> Option<&'static str> {
        classify_devin_command_skill(cmd, cwd)
    }

    fn format_auth_error(&self, _st: &State, spec: &StartSpec, msg: &str) -> String {
        let clean = crate::acp_agents::scrub_secrets(msg, &spec.env);
        let low = clean.to_ascii_lowercase();
        if low.contains("invalid api key") || low.contains("api key was rejected") {
            return format!(
                "{clean}\nCheck your WINDSURF_API_KEY (and WINDSURF_API_SERVER_URL if using Enterprise) in Account Manager, or sign in via `{}`.",
                self.login_command()
            );
        }
        if is_auth_error(&clean)
            || low.contains("please log in")
            || low.contains("not logged in")
        {
            return format!(
                "{clean}\nSign in via Account Manager, run `{}` on this machine, or configure WINDSURF_API_KEY.",
                self.login_command()
            );
        }
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::acp::{apply_mode_with_dialect, handle_with_dialect};
    use yi_proto::{AgentId, SessionMode, ToolKind};

    fn devin_spec(perm: &str) -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin(crate::agents::devin::ID)),
            tool: ToolKind::Acp,
            mode: SessionMode::Structured,
            cwd: "/tmp".into(),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: perm.to_string(),
            command: None,
            program: "devin".into(),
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
            display_name: "Devin".into(),
            sample_process_tree: false,
        }
    }

    fn devin_init_result() -> Value {
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                "mcpCapabilities": {"http": true, "sse": true},
                "sessionCapabilities": {"list": {}, "delete": {}, "additionalDirectories": {}, "close": {}}
            },
            "authMethods": [{"id": "devin-browser", "name": "Devin Browser"}]
        })
    }

    fn devin_session_new_result(current_mode: &str, with_models: bool) -> Value {
        let model_opts = if with_models {
            json!([
                {"value": "devin-sonnet", "name": "Devin Sonnet"},
                {"value": "devin-opus", "name": "Devin Opus"}
            ])
        } else {
            json!([])
        };
        json!({
            "sessionId": "devin-s1",
            "modes": {
                "currentModeId": current_mode,
                "availableModes": [
                    {"id": "accept-edits", "name": "Accept Edits"},
                    {"id": "smart", "name": "Smart"},
                    {"id": "ask", "name": "Ask"},
                    {"id": "plan", "name": "Plan"},
                    {"id": "bypass", "name": "Bypass"}
                ]
            },
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": if with_models { "devin-sonnet" } else { "" },
                    "options": model_opts
                },
                {
                    "id": "thought_level",
                    "category": "thought_level",
                    "currentValue": "medium",
                    "options": [
                        {"value": "low", "name": "Low"},
                        {"value": "medium", "name": "Medium"},
                        {"value": "high", "name": "High"}
                    ]
                }
            ]
        })
    }

    #[test]
    fn probe_and_build_args_always_include_in_process_model() {
        let d = DevinDialect::new();
        assert_eq!(
            d.probe_args(),
            vec!["acp", "--process-model", "in-process"]
        );
        let mut spec = devin_spec("default");
        spec.extra_args = vec!["--verbose".into()];
        assert_eq!(
            d.build_args(&spec),
            vec!["acp", "--process-model", "in-process", "--verbose"]
        );
    }

    #[test]
    fn native_mode_mapping_prevents_silent_escalation_and_passes_unknown_modes() {
        let d = DevinDialect::new();
        assert_eq!(d.map_native_mode(""), "accept-edits");
        assert_eq!(d.map_native_mode("default"), "accept-edits");
        assert_eq!(d.map_native_mode("acceptEdits"), "accept-edits");
        assert_eq!(d.map_native_mode("auto"), "smart");
        assert_eq!(d.map_native_mode("plan"), "plan");
        assert_eq!(d.map_native_mode("bypass"), "bypass");
        assert_eq!(d.map_native_mode("ask"), "ask");

        // Unmapping `accept-edits` preserves `default` when current perm is `default`
        assert_eq!(d.unmap_native_mode("accept-edits", "default"), "default");
        assert_eq!(d.unmap_native_mode("accept-edits", "acceptEdits"), "acceptEdits");
        assert_eq!(d.unmap_native_mode("accept-edits", "plan"), "acceptEdits");
        assert_eq!(d.unmap_native_mode("smart", "default"), "auto");
        assert_eq!(d.unmap_native_mode("plan", "default"), "plan");
        assert_eq!(d.unmap_native_mode("bypass", "default"), "bypass");
        assert_eq!(d.unmap_native_mode("ask", "default"), "ask");
    }

    #[test]
    fn dispatch_handshake_keeps_default_mode_and_switches_plan_without_escalation() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let spec = devin_spec("default");
        let mut st = State::default();
        st.perm = "default".into();
        let mut d = DevinDialect::new();
        d.init_state(&mut st, &spec);

        let init_id = st.req(Pending::Init, "initialize", json!({}))["id"]
            .as_u64()
            .unwrap();
        let outs = handle_with_dialect(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": init_id, "result": devin_init_result()}),
            &em,
            &mut d,
        )
        .unwrap();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["method"], "session/new");

        let new_id = outs[0]["id"].as_u64().unwrap();
        let outs2 = handle_with_dialect(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": new_id, "result": devin_session_new_result("accept-edits", true)}),
            &em,
            &mut d,
        )
        .unwrap();
        // `default` maps to `accept-edits`, which matches currentModeId -> no redundant set_mode
        assert!(
            !outs2.iter().any(|m| m["method"] == "session/set_mode"),
            "unexpected set_mode emitted: {outs2:?}"
        );
        assert_eq!(st.perm, "default");
        assert_eq!(st.native_mode.as_deref(), Some("accept-edits"));
        assert!(apply_mode_with_dialect(&mut st, &d, false).is_none());

        // Switch to `plan`, then back to `default`
        st.perm = "plan".into();
        let plan_req = apply_mode_with_dialect(&mut st, &d, false).unwrap();
        assert_eq!(plan_req["method"], "session/set_mode");
        assert_eq!(plan_req["params"]["modeId"], "plan");

        st.perm = "default".into();
        let back_req = apply_mode_with_dialect(&mut st, &d, true).unwrap();
        assert_eq!(back_req["method"], "session/set_mode");
        assert_eq!(back_req["params"]["modeId"], "accept-edits");

        // Server pushes `current_mode_update("accept-edits")` -> `st.perm` must stay `"default"`
        let _ = handle_with_dialect(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "devin-s1",
                    "update": {
                        "sessionUpdate": "current_mode_update",
                        "currentModeId": "accept-edits"
                    }
                }
            }),
            &em,
            &mut d,
        )
        .unwrap();
        assert_eq!(st.perm, "default");
    }

    #[test]
    fn prompt_auth_errors_are_formatted_with_actionable_guidance() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = devin_spec("default");
        let mut st = State::default();
        st.session_id = Some("devin-s1".into());
        st.prompting = true;
        let mut d = DevinDialect::new();
        d.init_state(&mut st, &spec);

        let pid = st.req(Pending::Prompt, "session/prompt", json!({"sessionId": "devin-s1"}))["id"]
            .as_u64()
            .unwrap();
        let _ = handle_with_dialect(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": pid,
                "error": {
                    "code": -32000,
                    "message": "Please log in to use Devin. Use `/login` to authenticate again."
                }
            }),
            &em,
            &mut d,
        )
        .unwrap();

        let errs: Vec<String> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Error { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("Account Manager"), "{}", errs[0]);
        assert!(errs[0].contains("--force-manual-token-flow"), "{}", errs[0]);
        assert!(errs[0].contains("WINDSURF_API_KEY"), "{}", errs[0]);

        // Invalid API key error guidance mentions both Windsurf env vars
        let invalid = d.format_auth_error(
            &st,
            &spec,
            "Authentication failed: that API key was rejected by the Windsurf API server: Authentication required: invalid api key",
        );
        assert!(invalid.contains("WINDSURF_API_KEY"), "{invalid}");
        assert!(invalid.contains("WINDSURF_API_SERVER_URL"), "{invalid}");
    }

    #[test]
    fn model_and_effort_switching_fallback_usage_and_load_fallback_work() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = devin_spec("default");
        spec.resume = Some("missing-sid".into());
        let mut st = State::default();
        let mut d = DevinDialect::new();
        d.init_state(&mut st, &spec);

        // Handshake -> session/load -> -32016 Session not found -> automatic fallback to session/new
        let init_id = st.req(Pending::Init, "initialize", json!({}))["id"]
            .as_u64()
            .unwrap();
        let outs = handle_with_dialect(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": init_id, "result": devin_init_result()}),
            &em,
            &mut d,
        )
        .unwrap();
        assert_eq!(outs[0]["method"], "session/load");
        let load_id = outs[0]["id"].as_u64().unwrap();
        let fallback = handle_with_dialect(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": load_id, "error": {"code": -32016, "message": "Session not found"}}),
            &em,
            &mut d,
        )
        .unwrap();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0]["method"], "session/new");

        let new_id = fallback[0]["id"].as_u64().unwrap();
        let _ = handle_with_dialect(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": new_id, "result": devin_session_new_result("accept-edits", true)}),
            &em,
            &mut d,
        )
        .unwrap();
        assert_eq!(d.model_config_id.as_deref(), Some("model"));

        // Model switch uses session/set_config_option when model_config_id is known
        let set_model = d.build_model_set(&mut st, "devin-s1", "devin-opus");
        assert_eq!(set_model["method"], "session/set_config_option");
        assert_eq!(set_model["params"]["configId"], "model");
        assert_eq!(set_model["params"]["value"], "devin-opus");
        st.pending.clear();
        st.switching = None;

        // Effort switch uses session/set_config_option with thought_level
        let set_eff = d.on_set_effort(&mut st, "high".into()).unwrap();
        assert_eq!(set_eff["method"], "session/set_config_option");
        assert_eq!(set_eff["params"]["configId"], "thought_level");
        assert_eq!(set_eff["params"]["value"], "high");
        st.pending.clear();

        // Fallback from session/set_model -32601 -> session/set_config_option("model")
        let mut d_legacy = DevinDialect::new();
        let mut st_legacy = State::default();
        st_legacy.session_id = Some("devin-s2".into());
        let first = d_legacy.build_model_set(&mut st_legacy, "devin-s2", "devin-opus");
        assert_eq!(first["method"], "session/set_model");
        let retry = d_legacy
            .on_set_model_error_fallback(&mut st_legacy, Some(-32601), "devin-opus")
            .unwrap();
        assert_eq!(retry["method"], "session/set_config_option");
        assert_eq!(retry["params"]["configId"], "model");
        assert_eq!(retry["params"]["value"], "devin-opus");

        // Usage update + prompt_usage accounting
        d.on_session_ready_usage(&mut st, &em, true);
        d.on_usage_update(
            &st,
            &json!({"cost": {"amount": 0.04, "currency": "USD"}}),
            Some(0.25),
        );
        d.on_prompt_done_usage(
            &mut st,
            &spec,
            &em,
            &json!({"usage": {"inputTokens": 100, "outputTokens": 50, "cachedReadTokens": 20}}),
        );
        let usages: Vec<Usage> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Usage { usage } => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1);
        assert_eq!(usages[0].input_tokens, 100);
        assert_eq!(usages[0].output_tokens, 50);
        assert_eq!(usages[0].cache_read_tokens, 20);
        assert!((usages[0].cost_usd - 0.04).abs() < 1e-6);
    }

    #[test]
    fn timeout_diagnostics_scrub_windsurf_api_key() {
        let mut d = DevinDialect::new();
        let mut st = State::default();
        let spec = devin_spec("default");
        let secret = "sk-ws-super-secret-value-12345";
        let mut env = BTreeMap::new();
        env.insert("WINDSURF_API_KEY".into(), secret.into());

        d.on_non_json_stdout(&mut st, &format!("debug banner key={secret}"));
        let stderr = vec![format!("fatal: rejected {secret}")];
        let (msg, detail) = d.on_startup_timeout(&st, &spec, &stderr, &env, "Devin");
        assert!(!msg.contains(secret), "secret leaked in timeout msg: {msg}");
        assert!(msg.contains("stderr:"), "{msg}");
        assert!(msg.contains("non-JSON stdout:"), "{msg}");
        let det = detail.unwrap();
        assert_eq!(det.key, "acp.startupTimeoutDiag");
        assert!(
            !det.params["diagnostics"]
                .as_str()
                .unwrap_or("")
                .contains(secret)
        );
    }

    #[test]
    fn format_auth_error_scrubs_secrets_for_auth_and_non_auth_errors() {
        let d = DevinDialect::new();
        let st = State::default();
        let mut spec = devin_spec("default");
        let secret = "sk-ws-super-secret-dialect-42";
        spec.env.insert("WINDSURF_API_KEY".into(), secret.into());

        let invalid = d.format_auth_error(
            &st,
            &spec,
            &format!("Authentication failed: invalid api key {secret}"),
        );
        assert!(invalid.contains("[REDACTED]"), "{invalid}");
        assert!(!invalid.contains(secret), "{invalid}");
        assert!(invalid.contains("WINDSURF_API_KEY"), "{invalid}");

        let login = d.format_auth_error(
            &st,
            &spec,
            &format!("Please log in to use Devin (token={secret})"),
        );
        assert!(login.contains("[REDACTED]"), "{login}");
        assert!(!login.contains(secret), "{login}");
        assert!(login.contains("--force-manual-token-flow"), "{login}");

        let non_auth = d.format_auth_error(
            &st,
            &spec,
            &format!("Upstream proxy timeout while forwarding {secret}"),
        );
        assert!(non_auth.contains("[REDACTED]"), "{non_auth}");
        assert!(!non_auth.contains(secret), "{non_auth}");
    }

    #[test]
    fn prompt_error_drains_accumulated_usage_without_leaking_to_next_turn() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = devin_spec("default");
        let mut d = DevinDialect::new();
        let mut st = State::default();
        d.init_state(&mut st, &spec);
        d.on_session_ready_usage(&mut st, &em, true);

        // Turn 1 accumulates $0.03 then errors: usage must be drained and emitted on error.
        d.on_usage_update(
            &st,
            &json!({"cost": {"amount": 0.03, "currency": "USD"}}),
            None,
        );
        let mut out = Vec::new();
        d.on_prompt_error(&mut st, &em, &mut out);
        assert_eq!(d.turn_cost_usd, 0.0);
        assert_eq!(d.turn_credits, 0.0);

        // Turn 2 accumulates cumulative $0.05 -> delta must be $0.02 only (no $0.03 leakage).
        d.on_usage_update(
            &st,
            &json!({"cost": {"amount": 0.05, "currency": "USD"}}),
            None,
        );
        d.on_prompt_done_usage(&mut st, &spec, &em, &json!({}));

        let usages: Vec<Usage> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Usage { usage } => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 2);
        assert!((usages[0].cost_usd - 0.03).abs() < 1e-6);
        assert!((usages[1].cost_usd - 0.02).abs() < 1e-6);

        // Concurrent prompt error also clears any accumulated partial usage.
        d.on_usage_update(
            &st,
            &json!({"cost": {"amount": 0.08, "currency": "USD"}}),
            None,
        );
        d.on_concurrent_prompt_error(&mut st);
        assert_eq!(d.turn_cost_usd, 0.0);
        assert_eq!(d.turn_credits, 0.0);
    }

    #[test]
    fn devin_command_skill_classification_filters_local_and_namespaced_skills_from_cold_cache() {
        use crate::adapters::acp::parse_available_commands;
        use crate::agents::devin::DevinAgent;
        use crate::agents::AgentSkills;
        use crate::skills::{filter_cacheable_builtin_commands, merge_cold_commands};

        let tmp = tempfile::tempdir().unwrap();
        let host_home = tmp.path().join("home");
        let repo = tmp.path().join("work").join("repo");
        let sub = repo.join("packages").join("app");
        let sibling = tmp.path().join("work").join("repo-other");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::create_dir_all(&host_home).unwrap();

        let repo_skill_path = repo.join(".devin/skills/repo-lint/SKILL.md");
        let agents_skill_path = host_home.join(".agents/skills/windows-remote/SKILL.md");
        let kiro_skill_path = host_home.join(".kiro/skills/windows-remote/SKILL.md");
        let sibling_skill_path = sibling.join(".devin/skills/sibling-lint/SKILL.md");

        let update = json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {
                    "name": "login",
                    "description": "Sign in to Devin",
                    "_meta": {"cognition.ai/category": "Account"}
                },
                {
                    "name": "plan",
                    "description": "Switch to plan mode",
                    "_meta": {"cognition.ai/category": "Session"}
                },
                {
                    "name": "compact",
                    "description": "Compact conversation context",
                    "_meta": {"cognition.ai/category": "Session"}
                },
                {
                    "name": "doctor",
                    "description": "Inspect CLI diagnostics",
                    "_meta": {"cognition.ai/category": "System"}
                },
                {
                    "name": "declarative-repo-setup",
                    "description": "Set up declarative repository configuration",
                    "_meta": {"cognition.ai/category": "Skills"}
                },
                {
                    "name": "upload-secrets",
                    "description": "Upload repository secrets",
                    "_meta": {"cognition.ai/category": "Skills", "cognition.ai/sourcePath": "   "}
                },
                {
                    "name": "repo-lint",
                    "description": "Run repository lint checks",
                    "_meta": {
                        "cognition.ai/category": "Skills",
                        "cognition.ai/sourcePath": repo_skill_path.to_string_lossy()
                    }
                },
                {
                    "name": "agents:windows-remote",
                    "description": "Remote Windows helper",
                    "_meta": {
                        "cognition.ai/category": "Skills",
                        "cognition.ai/sourcePath": agents_skill_path.to_string_lossy()
                    }
                },
                {
                    "name": "kiro:windows-remote",
                    "description": "Cross-tool Windows helper",
                    "_meta": {
                        "cognition.ai/category": "Skills",
                        "cognition.ai/sourcePath": kiro_skill_path.to_string_lossy()
                    }
                },
                {
                    "name": "sibling-lint",
                    "description": "Skill in sibling repo with shared prefix",
                    "_meta": {
                        "cognition.ai/category": "Skills",
                        "cognition.ai/sourcePath": sibling_skill_path.to_string_lossy()
                    }
                }
            ]
        });

        let parsed = parse_available_commands(&update, |c| {
            classify_devin_command_skill_with_home(c, &sub, &host_home)
        });
        let by_name: std::collections::HashMap<&str, (Option<&str>, Option<&str>)> = parsed
            .iter()
            .map(|c| (c.name.as_str(), (c.kind.as_deref(), c.scope.as_deref())))
            .collect();
        assert_eq!(by_name["login"], (None, None));
        assert_eq!(by_name["plan"], (None, None));
        assert_eq!(by_name["compact"], (None, None));
        assert_eq!(by_name["doctor"], (None, None));
        assert_eq!(
            by_name["declarative-repo-setup"],
            (Some("skill"), Some("system"))
        );
        assert_eq!(by_name["upload-secrets"], (Some("skill"), Some("system")));
        assert_eq!(by_name["repo-lint"], (Some("skill"), Some("repo")));
        assert_eq!(
            by_name["agents:windows-remote"],
            (Some("skill"), Some("user"))
        );
        assert_eq!(
            by_name["kiro:windows-remote"],
            (Some("skill"), Some("user"))
        );
        assert_eq!(by_name["sibling-lint"], (Some("skill"), Some("user")));

        // Cold cache retains ONLY built-in commands + bundled system skills.
        let cached = filter_cacheable_builtin_commands(&parsed);
        let cached_names: Vec<&str> = cached.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            cached_names,
            vec![
                "login",
                "plan",
                "compact",
                "doctor",
                "declarative-repo-setup",
                "upload-secrets"
            ]
        );

        // Merge cold cache with live workspace/user SKILL.md discovery.
        let local_repo_skill = sub.join(".devin/skills/local-audit/SKILL.md");
        std::fs::create_dir_all(local_repo_skill.parent().unwrap()).unwrap();
        std::fs::write(
            &local_repo_skill,
            "---\nname: local-audit\ndescription: Local repo audit skill\n---\n",
        )
        .unwrap();
        let local_user_skill = host_home.join(".agents/skills/my-user-skill/SKILL.md");
        std::fs::create_dir_all(local_user_skill.parent().unwrap()).unwrap();
        std::fs::write(
            &local_user_skill,
            "---\nname: my-user-skill\ndescription: User skill\n---\n",
        )
        .unwrap();

        let devin = DevinAgent::new();
        let local = devin.scan_local_skills(&sub, None, &host_home);
        let merged = merge_cold_commands(cached, &local);
        let merged_map: std::collections::HashMap<&str, (Option<&str>, Option<&str>)> = merged
            .iter()
            .map(|c| (c.name.as_str(), (c.kind.as_deref(), c.scope.as_deref())))
            .collect();
        assert_eq!(merged_map["plan"], (None, None));
        assert_eq!(
            merged_map["declarative-repo-setup"],
            (Some("skill"), Some("system"))
        );
        assert_eq!(merged_map["local-audit"], (Some("skill"), Some("repo")));
        assert_eq!(merged_map["my-user-skill"], (Some("skill"), Some("user")));
        assert!(!merged_map.contains_key("kiro:windows-remote"));
        assert!(!merged_map.contains_key("agents:windows-remote"));
        assert!(!merged_map.contains_key("repo-lint"));

        // When cwd == host_home, skills under host_home must classify as `user`, never `repo`.
        let home_skill = json!({
            "name": "home-skill",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": host_home.join(".devin/skills/home-skill/SKILL.md").to_string_lossy()
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&home_skill, &host_home, &host_home),
            Some("user")
        );
    }

    #[test]
    fn devin_command_skill_classification_handles_windows_paths_and_case_boundaries() {
        let win_home = Path::new(r"C:\Users\Alice");
        let win_repo = Path::new(r"C:\Work\MyRepo");

        // Mixed-case backslash path under repo -> "repo"
        let in_repo = json!({
            "name": "win-repo-skill",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"c:\work\myrepo\.devin\skills\win-repo-skill\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&in_repo, win_repo, win_home),
            Some("repo")
        );

        // Verbatim \\?\ prefix + forward slashes under repo -> "repo"
        let verbatim = json!({
            "name": "win-verbatim",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"\\?\C:\WORK\MYREPO/.cognition/skills/win-verbatim/SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&verbatim, win_repo, win_home),
            Some("repo")
        );

        // Prefix boundary: C:\Work\MyRepo2 must NOT match C:\Work\MyRepo -> "user"
        let prefix_trap = json!({
            "name": "other-repo",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"C:\Work\MyRepo2\.devin\skills\other-repo\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&prefix_trap, win_repo, win_home),
            Some("user")
        );

        // User-home directory with different letter casing when cwd == host_home -> "user"
        let home_case_diff = json!({
            "name": "home-skill",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"c:\users\alice\AppData\Roaming\devin\skills\home-skill\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(
                &home_case_diff,
                Path::new(r"c:\users\alice"),
                win_home,
            ),
            Some("user")
        );

        // User-profile cross-tool skill -> "user"
        let user_kiro = json!({
            "name": "kiro:windows-remote",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"C:\Users\Alice\.kiro\skills\windows-remote\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&user_kiro, win_repo, win_home),
            Some("user")
        );

        // Windows `..` traversal escaping repo must NEVER classify as "repo"
        let win_dotdot_escape = json!({
            "name": "escaped-win",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"C:\Work\MyRepo\..\MyRepo2\.devin\skills\escaped-win\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&win_dotdot_escape, win_repo, win_home),
            Some("user")
        );

        // Windows relative paths resolve against `cwd` (never daemon process CWD)
        let win_rel_in_repo = json!({
            "name": "win-rel",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r".devin\skills\win-rel\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&win_rel_in_repo, win_repo, win_home),
            Some("repo")
        );

        let win_rel_escape = json!({
            "name": "win-rel-escape",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"..\MyRepo2\.devin\skills\win-rel-escape\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&win_rel_escape, win_repo, win_home),
            Some("user")
        );

        // Windows `.` and `\\` segments inside repo normalize cleanly to "repo"
        let win_dots_slashes = json!({
            "name": "win-dots",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"C:\Work\\MyRepo\.\sub\..\.devin\\skills\win-dots\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&win_dots_slashes, win_repo, win_home),
            Some("repo")
        );

        // UNC share boundary: `..` cannot cross past `\\server\share`
        let unc_repo = Path::new(r"\\server\share\repo");
        let unc_escape = json!({
            "name": "unc-escape",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": r"\\server\share\repo\..\..\other\.devin\skills\unc-escape\SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&unc_escape, unc_repo, win_home),
            Some("user")
        );

        // Session cwd at home ancestors (`C:\`, `C:\Users`) must still keep `$HOME` skills as "user"
        assert_eq!(
            classify_devin_command_skill_with_home(&user_kiro, Path::new(r"C:\"), win_home),
            Some("user")
        );
        assert_eq!(
            classify_devin_command_skill_with_home(&user_kiro, Path::new(r"C:\Users"), win_home),
            Some("user")
        );
    }

    #[test]
    fn devin_command_skill_handles_relative_dotdot_dot_double_slash_case_category_and_home_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        let host_home = tmp.path().join("home").join("alice");
        let repo = tmp.path().join("work").join("repo");
        let existing_sub = repo.join("packages").join("app");
        let sibling = tmp.path().join("work").join("repo-other");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&existing_sub).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::create_dir_all(&host_home).unwrap();

        // 1. Relative sourcePath resolves against session cwd (in-repo vs escaping sibling)
        let rel_in_repo = json!({
            "name": "rel-skill",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": ".devin/skills/rel/SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&rel_in_repo, &repo, &host_home),
            Some("repo")
        );

        let rel_escape = json!({
            "name": "rel-escape",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": "../repo-other/.devin/skills/x/SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&rel_escape, &repo, &host_home),
            Some("user")
        );

        // 2. Unix `..` traversal escaping repo (both existing and non-existent intermediate dirs) -> "user"
        let escape_direct = format!("{}/../repo-other/.devin/skills/x/SKILL.md", repo.display());
        let escape_missing_mid = format!(
            "{}/missing/../../repo-other/.devin/skills/x/SKILL.md",
            repo.display()
        );
        let escape_existing_mid = format!(
            "{}/packages/app/../../../repo-other/.devin/skills/x/SKILL.md",
            repo.display()
        );
        for bad_src in [escape_direct, escape_missing_mid, escape_existing_mid] {
            let cmd = json!({
                "name": "escaped",
                "_meta": {"cognition.ai/category": "Skills", "cognition.ai/sourcePath": bad_src}
            });
            assert_eq!(
                classify_devin_command_skill_with_home(&cmd, &existing_sub, &host_home),
                Some("user"),
                "expected 'user' for escaped sourcePath: {bad_src}"
            );
        }

        // 3. `.` and `//` in both sourcePath and cwd match normally as "repo"
        let messy_repo_src = format!(
            "{}//./packages/../.devin//skills/./clean/SKILL.md",
            repo.display()
        );
        let messy_cwd = PathBuf::from(format!("{}//.", existing_sub.display()));
        let messy_cmd = json!({
            "name": "clean",
            "_meta": {"cognition.ai/category": "Skills", "cognition.ai/sourcePath": messy_repo_src}
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&messy_cmd, &messy_cwd, &host_home),
            Some("repo")
        );

        // 4. Case-insensitive and whitespace-trimmed `cognition.ai/category`
        for cat in ["skills", "SKILLS", " Skills "] {
            let sys_cmd = json!({
                "name": "sys-skill",
                "_meta": {"cognition.ai/category": cat}
            });
            assert_eq!(
                classify_devin_command_skill_with_home(&sys_cmd, &repo, &host_home),
                Some("system"),
                "category={cat:?} without sourcePath should be system"
            );

            let user_cmd = json!({
                "name": "user-skill",
                "_meta": {
                    "cognition.ai/category": cat,
                    "cognition.ai/sourcePath": host_home.join(".kiro/skills/x/SKILL.md").to_string_lossy()
                }
            });
            assert_eq!(
                classify_devin_command_skill_with_home(&user_cmd, &repo, &host_home),
                Some("user"),
                "category={cat:?} under host_home should be user"
            );

            let repo_cmd = json!({
                "name": "repo-skill",
                "_meta": {
                    "cognition.ai/category": cat,
                    "cognition.ai/sourcePath": repo.join(".devin/skills/x/SKILL.md").to_string_lossy()
                }
            });
            assert_eq!(
                classify_devin_command_skill_with_home(&repo_cmd, &repo, &host_home),
                Some("repo"),
                "category={cat:?} under repo should be repo"
            );
        }

        // 5. Session cwd at Unix ancestors of host_home (`/` and `/home`) keeps `$HOME` skills as "user"
        let unix_home = Path::new("/home/alice");
        let home_skill = json!({
            "name": "kiro:windows-remote",
            "_meta": {
                "cognition.ai/category": "Skills",
                "cognition.ai/sourcePath": "/home/alice/.kiro/skills/windows-remote/SKILL.md"
            }
        });
        assert_eq!(
            classify_devin_command_skill_with_home(&home_skill, Path::new("/"), unix_home),
            Some("user")
        );
        assert_eq!(
            classify_devin_command_skill_with_home(&home_skill, Path::new("/home"), unix_home),
            Some("user")
        );
    }

    #[test]
    fn dispatch_available_commands_update_persists_only_cacheable_devin_commands() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = devin_spec("default");
        let mut st = State::default();
        st.session_id = Some("devin-s1".into());
        let mut d = DevinDialect::new();
        d.init_state(&mut st, &spec);

        let _ = handle_with_dialect(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "devin-s1",
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [
                            {
                                "name": "plan",
                                "description": "Enter plan mode",
                                "_meta": {"cognition.ai/category": "Session"}
                            },
                            {
                                "name": "declarative-repo-setup",
                                "description": "System setup skill",
                                "_meta": {"cognition.ai/category": "Skills"}
                            },
                            {
                                "name": "kiro:windows-remote",
                                "description": "External user skill",
                                "_meta": {
                                    "cognition.ai/category": "Skills",
                                    "cognition.ai/sourcePath": "/nonexistent/home/.kiro/skills/windows-remote/SKILL.md"
                                }
                            }
                        ]
                    }
                }
            }),
            &em,
            &mut d,
        )
        .unwrap();

        let live_cmds = hub.session_commands("s").unwrap();
        let live_summary: Vec<(&str, Option<&str>, Option<&str>)> = live_cmds
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref()))
            .collect();
        assert_eq!(
            live_summary,
            vec![
                ("plan", None, None),
                ("declarative-repo-setup", Some("skill"), Some("system")),
                ("kiro:windows-remote", Some("skill"), Some("user")),
            ]
        );

        let sess_agent_key = hub
            .list()
            .into_iter()
            .find(|s| s.id == "s")
            .and_then(|s| s.agent_id().map(|a| a.as_str().to_string()))
            .expect("test session agent key");
        let persisted = hub.store.load_tool_commands(&sess_agent_key).unwrap();
        let persisted_summary: Vec<(&str, Option<&str>, Option<&str>)> = persisted
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref()))
            .collect();
        assert_eq!(
            persisted_summary,
            vec![
                ("plan", None, None),
                ("declarative-repo-setup", Some("skill"), Some("system")),
            ]
        );

        // Also verify Hub::save_probed_tool_commands under the real "devin" agent key.
        let devin_id = AgentId::builtin(crate::agents::devin::ID);
        hub.save_probed_tool_commands(&devin_id, &live_cmds, None);
        let devin_cached = hub.store.load_tool_commands(crate::agents::devin::ID).unwrap();
        let devin_summary: Vec<(&str, Option<&str>, Option<&str>)> = devin_cached
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref()))
            .collect();
        assert_eq!(
            devin_summary,
            vec![
                ("plan", None, None),
                ("declarative-repo-setup", Some("skill"), Some("system")),
            ]
        );
    }
}
