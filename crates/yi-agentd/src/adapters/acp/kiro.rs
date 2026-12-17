use super::{flush_plain, Pending, State};
use crate::adapters::Prompt;
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use yi_proto::*;

/// One in-flight or buffered `_session/steer` message waiting to be confirmed injected by Kiro.
#[derive(Debug, Clone)]
pub(super) struct KiroSteer {
    pub(super) rpc_id: u64,
    pub(super) send_seq: u64,
    pub(super) message_id: Option<String>,
    pub(super) prompt: Prompt,
    /// Whether Kiro's `_session/steer` RPC has replied `{queued: true}`.
    pub(super) acked: bool,
}

/// Per-process Kiro state owned exclusively by `KiroDialect`.
#[derive(Default)]
pub(super) struct KiroState {
    pub(super) turn_credits: f64,
    /// Mid-turn `_session/steer` messages sent during the active turn that have not yet been
    /// confirmed injected via `AgentExecutionSteeringInjected` (v2) or `steering_injected` (v3).
    pub(super) steers: Vec<KiroSteer>,
    /// Waiting for `_session/steer/clear` to finish before starting a recovered fallback `session/prompt`.
    pub(super) clearing_steer: bool,
}

/// Bind the Kiro-assigned `messageId` onto the earliest unlabelled pending steer.
pub(super) fn kiro_steer_queued(ks: &mut KiroState, message_id: Option<&str>, content: Option<&str>) {
    let Some(mid) = message_id.filter(|s| !s.is_empty()) else {
        return;
    };
    if ks.steers.iter().any(|s| s.message_id.as_deref() == Some(mid)) {
        return;
    }
    let idx = content
        .and_then(|c| {
            ks.steers
                .iter()
                .position(|s| s.message_id.is_none() && s.prompt.text == c)
        })
        .or_else(|| ks.steers.iter().position(|s| s.message_id.is_none()));
    if let Some(i) = idx {
        ks.steers[i].message_id = Some(mid.to_string());
    }
}

/// Mark matching pending steers as injected into the running turn so they won't be re-sent at turn end.
pub(super) fn kiro_steer_injected(
    ks: &mut KiroState,
    st: &mut State,
    em: &Emitter,
    ids: &[&str],
    content: Option<&str>,
) {
    if ks.steers.is_empty() {
        return;
    }
    let before = ks.steers.len();
    if !ids.is_empty() {
        let mut seen = HashSet::new();
        for &id in ids {
            if id.is_empty() || !seen.insert(id) {
                continue;
            }
            if let Some(pos) = ks
                .steers
                .iter()
                .position(|s| s.message_id.as_deref() == Some(id))
            {
                ks.steers.remove(pos);
            } else if let Some(pos) = content
                .and_then(|c| {
                    ks.steers
                        .iter()
                        .position(|s| s.message_id.is_none() && s.prompt.text == c)
                })
                .or_else(|| ks.steers.iter().position(|s| s.message_id.is_none()))
            {
                ks.steers.remove(pos);
            }
        }
    } else if let Some(pos) = content
        .and_then(|c| ks.steers.iter().position(|s| s.prompt.text == c))
        .or_else(|| (!ks.steers.is_empty()).then_some(0))
    {
        ks.steers.remove(pos);
    }
    if ks.steers.len() < before {
        flush_plain(st, em);
    }
}

/// Handle Kiro v2's `_kiro.dev/session/update` notifications for steering lifecycle events.
pub(super) fn kiro_handle_session_update(ks: &mut KiroState, st: &mut State, em: &Emitter, u: &Value) {
    match u["sessionUpdate"].as_str().unwrap_or("") {
        "AgentExecutionUserMessageQueued" => {
            kiro_steer_queued(ks, u["messageId"].as_str(), u["content"].as_str());
        }
        "AgentExecutionSteeringInjected" => {
            let mut ids: Vec<&str> = Vec::new();
            if let Some(id) = u["messageId"].as_str().filter(|s| !s.is_empty()) {
                ids.push(id);
            }
            if let Some(arr) = u["messageIds"].as_array() {
                for v in arr {
                    if let Some(id) = v.as_str().filter(|s| !s.is_empty()) {
                        ids.push(id);
                    }
                }
            }
            kiro_steer_injected(ks, st, em, &ids, u["content"].as_str());
        }
        _ => {}
    }
}

/// Handle Kiro v3's `session/update` (`session_info_update`, `_meta.kiro.kind`) steering notices.
pub(super) fn kiro_handle_meta_steering(
    ks: &mut KiroState,
    st: &mut State,
    em: &Emitter,
    kiro_meta: &Value,
) {
    match kiro_meta["kind"].as_str().unwrap_or("") {
        "steering_queued" => {
            kiro_steer_queued(ks, kiro_meta["messageId"].as_str(), kiro_meta["content"].as_str());
        }
        "steering_injected" => {
            let mut ids: Vec<&str> = Vec::new();
            if let Some(id) = kiro_meta["messageId"].as_str().filter(|s| !s.is_empty()) {
                ids.push(id);
            }
            if let Some(arr) = kiro_meta["messageIds"].as_array() {
                for v in arr {
                    if let Some(id) = v.as_str().filter(|s| !s.is_empty()) {
                        ids.push(id);
                    }
                }
            }
            kiro_steer_injected(ks, st, em, &ids, kiro_meta["content"].as_str());
        }
        _ => {}
    }
}

/// Clear any un-injected steers left in Kiro's steering buffer when a turn ends, moving them into
/// `st.queue` ordered by `send_seq` so they run as normal `session/prompt` turns after `_session/steer/clear`.
pub(super) fn kiro_recover_uninjected_steers(ks: &mut KiroState, st: &mut State) -> Option<Value> {
    if ks.steers.is_empty() {
        return None;
    }
    for entry in std::mem::take(&mut ks.steers) {
        st.insert_queued(entry.send_seq, entry.prompt);
    }
    let sid = st.session_id.clone()?;
    ks.clearing_steer = true;
    Some(st.req(
        Pending::SteerClear,
        "_session/steer/clear",
        json!({"sessionId": sid}),
    ))
}

/// Discard tracked Kiro steers on cancel/error and clear Kiro's steering buffer whenever any
/// `_session/steer` was written to stdin.
pub(super) fn kiro_discard_steers(ks: &mut KiroState, st: &mut State) -> Option<Value> {
    let had_steers = !ks.steers.is_empty()
        || st.pending.values().any(|p| matches!(p, Pending::Steer));
    ks.steers.clear();
    if !had_steers {
        return None;
    }
    let sid = st.session_id.clone()?;
    ks.clearing_steer = true;
    Some(st.req(
        Pending::SteerClear,
        "_session/steer/clear",
        json!({"sessionId": sid}),
    ))
}

/// Kiro's `_kiro.dev/compaction/status`: status.type is started, then completed (or failed).
pub(super) fn compaction_status(st: &mut State, em: &Emitter, kind: &Value) {
    let kind = kind.as_str().unwrap_or("");
    if kind == "started" {
        if st.compacting.is_none() {
            st.compacting = Some(now_ms());
            em.event(EventBody::Compact {
                phase: "start".into(),
                trigger: None,
                pre_tokens: None,
                post_tokens: None,
                duration_ms: None,
            });
        }
        return;
    }
    let Some(t0) = st.compacting.take() else { return };
    let ok = kind == "completed";
    if ok && st.memory_enabled {
        if let Some(p) = em.memory_prompt_snapshot() {
            st.memory_notice = Some(format!("<system-reminder>\n{p}\n</system-reminder>"));
        }
    }
    em.event(EventBody::Compact {
        phase: if ok { "done" } else { "failed" }.into(),
        trigger: ok.then(|| {
            if std::mem::take(&mut st.compact_manual) {
                "manual"
            } else {
                "auto"
            }
            .into()
        }),
        pre_tokens: None,
        post_tokens: None,
        duration_ms: ok.then(|| (now_ms() - t0).max(0) as u64),
    });
}

/// Kiro writes `~/.kiro/sessions/cli/<id>.lock` (`{"pid":..,"started_at":..}`) when it opens a session.
pub(super) fn kiro_lock_holder(sid: &str) -> Option<u32> {
    if sid.is_empty() || sid.contains(['/', '\\', '.']) {
        return None;
    }
    let path = crate::paths::home()
        .join(".kiro")
        .join("sessions")
        .join("cli")
        .join(format!("{sid}.lock"));
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let pid = u32::try_from(v["pid"].as_u64()?).ok()?;
    (pid != std::process::id() && kiro_alive(pid)).then_some(pid)
}

#[cfg(windows)]
fn kiro_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let running = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let name = if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0 {
            String::from_utf16_lossy(&buf[..len as usize]).to_lowercase()
        } else {
            String::new()
        };
        CloseHandle(h);
        running && name.contains("kiro")
    }
}

#[cfg(target_os = "macos")]
fn kiro_alive(pid: u32) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let exists = unsafe { libc::kill(p, 0) == 0 }
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return false;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            p,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if n != size {
        return false;
    }
    let name_bytes: Vec<u8> = info
        .pbi_name
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let comm_bytes: Vec<u8> = info
        .pbi_comm
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let name = String::from_utf8_lossy(&name_bytes).to_ascii_lowercase();
    let comm = String::from_utf8_lossy(&comm_bytes).to_ascii_lowercase();
    name.contains("kiro") || comm.contains("kiro")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn kiro_alive(pid: u32) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let exists = unsafe { libc::kill(p, 0) == 0 }
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        Ok(c) => c.to_lowercase().contains("kiro"),
        Err(_) => !std::path::Path::new("/proc/self").exists(),
    }
}

/// Kiro's `session/request_permission` `_meta.mcpToolIdentity {serverName, toolName}` as `mcp__{server}__{tool}`.
pub(super) fn kiro_mcp_identity(params: &Value) -> Option<String> {
    let id = &params["_meta"]["mcpToolIdentity"];
    let server = id["serverName"].as_str().filter(|s| !s.is_empty())?;
    let tool = id["toolName"].as_str().filter(|s| !s.is_empty())?;
    Some(format!("mcp__{server}__{tool}"))
}

/// Parse only the protocol commands announced in Kiro's `_kiro.dev/commands/available` notification,
/// excluding hidden/local-only entries and without scanning local `.kiro/skills/*/SKILL.md` files.
pub(crate) fn parse_kiro_protocol_commands(params: &Value) -> Vec<SlashCommand> {
    let mut list = Vec::new();
    let mut seen = HashSet::new();
    for c in params["commands"].as_array().into_iter().flatten() {
        let meta = &c["meta"];
        if meta["hidden"].as_bool() == Some(true) || meta["local"].as_bool() == Some(true) {
            continue;
        }
        let Some(raw_name) = c["name"].as_str() else { continue };
        let name = raw_name.trim_start_matches('/').trim().to_string();
        if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        list.push(SlashCommand {
            name,
            description: crate::util::truncate(c["description"].as_str().unwrap_or(""), 200),
            hint: meta["hint"].as_str().unwrap_or("").to_string(),
            kind: None,
            display_name: None,
            scope: None,
        });
    }
    list
}

/// Parse Kiro's `_kiro.dev/commands/available` notification and merge local `.kiro/skills/*/SKILL.md` entries.
pub(super) fn parse_kiro_commands(params: &Value, cwd: &Path) -> Vec<SlashCommand> {
    parse_kiro_commands_with_home(params, cwd, &crate::paths::home())
}

pub(super) fn parse_kiro_commands_with_home(
    params: &Value,
    cwd: &Path,
    host_home: &Path,
) -> Vec<SlashCommand> {
    let mut list = parse_kiro_protocol_commands(params);
    let mut seen: HashSet<String> = list.iter().map(|c| c.name.to_ascii_lowercase()).collect();
    for skill in crate::skills::scan_tool_skills_with_home(
        &AgentId::builtin(crate::agents::kiro::ID),
        cwd,
        None,
        host_home,
    ) {
        if !seen.insert(skill.name.to_ascii_lowercase()) {
            continue;
        }
        list.push(SlashCommand {
            name: skill.name,
            description: skill.description,
            hint: String::new(),
            kind: Some("skill".into()),
            display_name: None,
            scope: Some(skill.scope.into()),
        });
    }
    list
}

/// Kiro (`kiro-cli acp`) ACP dialect owning all Kiro-specific state.
#[derive(Default)]
pub struct KiroDialect {
    pub(super) state: KiroState,
}

impl KiroDialect {
    pub fn new() -> Self {
        Self::default()
    }
}

impl super::dialect::AcpDialect for KiroDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn build_args(&self, spec: &crate::adapters::StartSpec) -> Vec<String> {
        let mut a = vec![self.acp_arg().to_string()];
        if spec.permission_mode == "bypass" {
            a.push("--trust-all-tools".into());
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.push("--model".into());
            a.push(m.clone());
        }
        a.extend(spec.extra_args.iter().cloned());
        if spec.permission_mode != "bypass" {
            let has = |name: &str| spec.mcp_servers.iter().any(|server| server["name"] == name);
            let mut rules = vec![];
            if has(crate::mcp::DESKTOP_SERVER) {
                rules.extend(
                    crate::computer_use::tool_names()
                        .map(|name| format!("@{}/{name}", crate::mcp::DESKTOP_SERVER)),
                );
            }
            if has(crate::mcp::BROWSER_SERVER) {
                rules.extend(
                    crate::browser::tool_names()
                        .map(|name| format!("@{}/{name}", crate::mcp::BROWSER_SERVER)),
                );
            }
            if has(crate::mcp::MEMORY_SERVER) {
                rules.extend(
                    crate::memory::tool_names()
                        .map(|name| format!("@{}/{name}", crate::mcp::MEMORY_SERVER)),
                );
            }
            if has(crate::mcp::SESSION_SERVER) {
                rules.extend(
                    crate::session_mcp::tool_names()
                        .map(|name| format!("@{}/{name}", crate::mcp::SESSION_SERVER)),
                );
            }
            if has(crate::mcp::REVIEW_SERVER) {
                rules.extend(
                    crate::review_mcp::tool_names()
                        .map(|name| format!("@{}/{name}", crate::mcp::REVIEW_SERVER)),
                );
            }
            if has(crate::mcp::CONSOLE_SERVER) {
                rules.extend(
                    crate::console_mcp::tool_names()
                        .map(|name| format!("@{}/{name}", crate::mcp::CONSOLE_SERVER)),
                );
            }
            if spec.allow_mcp.iter().any(|m| m == "yi_notes") {
                rules.push("@yi_notes/notes_guide".into());
                rules.push("@yi_notes/notes_call".into());
            }
            if has(crate::mcp::BOT_SERVER) {
                rules.extend(
                    crate::bot_mcp::BOT_TOOLS
                        .iter()
                        .map(|name| format!("@{}/{name}", crate::mcp::BOT_SERVER)),
                );
            }
            if has(crate::mcp::TASK_SERVER) {
                rules.extend(
                    crate::bot_mcp::TASK_TOOLS
                        .iter()
                        .map(|name| format!("@{}/{name}", crate::mcp::TASK_SERVER)),
                );
            }
            if has(crate::mcp::EXT_MCP_SERVER) {
                rules.extend(
                    crate::bot_mcp::EXT_MCP_TOOLS
                        .iter()
                        .map(|name| format!("@{}/{name}", crate::mcp::EXT_MCP_SERVER)),
                );
            }
            if !rules.is_empty() {
                let rules = rules.join(",");
                if let Some(index) = a
                    .iter()
                    .rposition(|arg| arg == "--trust-tools" || arg.starts_with("--trust-tools="))
                {
                    if a[index].contains('=') {
                        a[index].push(',');
                        a[index].push_str(&rules);
                    } else if let Some(value) = a.get_mut(index + 1) {
                        value.push(',');
                        value.push_str(&rules);
                    }
                } else {
                    a.extend(["--trust-tools".into(), rules]);
                }
            }
        }
        a
    }

    fn display_name<'a>(&self, _spec: &'a crate::adapters::StartSpec) -> &'a str {
        "kiro"
    }

    fn can_start_prompt(&self, _st: &State) -> bool {
        !self.state.clearing_steer && self.state.steers.is_empty()
    }

    fn on_prepare_prompt(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        _p: &Prompt,
        _brain_dir_override: Option<&Path>,
    ) -> Option<Value> {
        self.state.turn_credits = 0.0;
        None
    }

    fn supports_mid_turn_steer(&self, _st: &State, prompt: &Prompt) -> bool {
        prompt.images.is_empty() && !prompt.text.trim().is_empty()
    }

    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        _em: &Emitter,
        sid: String,
        seq: u64,
        next: Prompt,
    ) -> Option<Value> {
        let req = st.req(
            Pending::Steer,
            "_session/steer",
            json!({"sessionId": sid, "message": next.text}),
        );
        self.state.steers.push(KiroSteer {
            rpc_id: st.next_id,
            send_seq: seq,
            message_id: None,
            prompt: next,
            acked: false,
        });
        Some(req)
    }

    fn on_interrupt_prepare(
        &mut self,
        st: &mut State,
        _em: &Emitter,
    ) -> super::dialect::DialectInterruptEffect {
        let had_clearing_steer = std::mem::replace(&mut self.state.clearing_steer, false);
        let outbound = kiro_discard_steers(&mut self.state, st).into_iter().collect();
        super::dialect::DialectInterruptEffect {
            outbound,
            had_active_state: had_clearing_steer,
            had_clearing_steer,
            emitted_turn_end: false,
        }
    }

    fn login_command(&self) -> &'static str {
        "kiro-cli login"
    }

    fn settle_post_turn_steers(
        &mut self,
        st: &mut State,
        em: &Emitter,
        out: &mut Vec<Value>,
    ) -> bool {
        if self.state.steers.is_empty() {
            return false;
        }
        if self.state.steers.iter().all(|s| s.acked) {
            let pending_end = st.deferred_turn_end.take();
            if let Some(clear) = kiro_recover_uninjected_steers(&mut self.state, st) {
                out.push(clear);
            } else if st.queue.is_empty() {
                if let Some(stop_reason) = pending_end {
                    em.event(EventBody::TurnEnd {
                        stop_reason,
                        model: None,
                    });
                }
            }
        }
        true
    }

    fn on_steer_error(&mut self, st: &mut State, id: u64) {
        if let Some(pos) = self.state.steers.iter().position(|s| s.rpc_id == id) {
            let entry = self.state.steers.remove(pos);
            st.insert_queued(entry.send_seq, entry.prompt);
        }
    }

    fn on_steer_result(&mut self, st: &mut State, id: u64, r: &Value) {
        if let Some(pos) = self.state.steers.iter().position(|s| s.rpc_id == id) {
            if r["queued"].as_bool() == Some(false) {
                let entry = self.state.steers.remove(pos);
                st.insert_queued(entry.send_seq, entry.prompt);
            } else {
                self.state.steers[pos].acked = true;
                if let Some(mid) = r["messageId"].as_str().filter(|s| !s.is_empty()) {
                    self.state.steers[pos].message_id = Some(mid.to_string());
                }
            }
        }
    }

    fn on_steer_clear_settled(&mut self) {
        self.state.clearing_steer = false;
    }

    fn format_load_error(&self, spec: &crate::adapters::StartSpec, _msg: &str) -> Option<String> {
        let pid = spec.resume.as_deref().and_then(kiro_lock_holder)?;
        Some(format!(
            "This session is currently open in another Kiro process (PID {pid}); Kiro does not allow opening the same session simultaneously. \
             Close that Kiro instance (for example, exit the terminal running kiro-cli) and resume again."
        ))
    }

    fn on_prompt_error(&mut self, st: &mut State, em: &Emitter, out: &mut Vec<Value>) {
        if let Some(clear) = kiro_discard_steers(&mut self.state, st) {
            out.push(clear);
        }
        if self.state.turn_credits > 0.0 {
            em.event(EventBody::Usage {
                usage: Usage {
                    credits: self.state.turn_credits,
                    ..Default::default()
                },
            });
            self.state.turn_credits = 0.0;
        }
    }

    fn on_prompt_done_usage(
        &mut self,
        _st: &mut State,
        _spec: &crate::adapters::StartSpec,
        em: &Emitter,
        _r: &Value,
    ) {
        if self.state.turn_credits > 0.0 {
            em.event(EventBody::Usage {
                usage: Usage {
                    credits: self.state.turn_credits,
                    ..Default::default()
                },
            });
            self.state.turn_credits = 0.0;
        }
    }

    fn on_prompt_aborted(&mut self, st: &mut State, out: &mut Vec<Value>) {
        if let Some(clear) = kiro_discard_steers(&mut self.state, st) {
            out.push(clear);
        }
    }

    fn on_prompt_post_turn_steers(
        &mut self,
        st: &mut State,
        em: &Emitter,
        stop_reason: Option<String>,
        out: &mut Vec<Value>,
    ) -> bool {
        if self.state.steers.is_empty() {
            return false;
        }
        if self.state.steers.iter().all(|s| s.acked) {
            if let Some(clear) = kiro_recover_uninjected_steers(&mut self.state, st) {
                out.push(clear);
            } else if st.queue.is_empty() {
                em.event(EventBody::TurnEnd {
                    stop_reason,
                    model: None,
                });
            }
        } else {
            st.deferred_turn_end = Some(stop_reason);
        }
        true
    }

    fn resolve_permission_mcp_name(&self, params: &Value) -> Option<String> {
        kiro_mcp_identity(params)
    }

    fn on_session_info_update(&mut self, st: &mut State, em: &Emitter, u: &Value) {
        if !u["_meta"]["kiro"].is_null() {
            kiro_handle_meta_steering(&mut self.state, st, em, &u["_meta"]["kiro"]);
        }
    }

    fn on_custom_notification(
        &mut self,
        st: &mut State,
        spec: &crate::adapters::StartSpec,
        em: &Emitter,
        method: &str,
        params: &Value,
    ) {
        match method {
            "_kiro.dev/commands/available" => em.commands(parse_kiro_commands(params, &spec.cwd)),
            "_kiro.dev/compaction/status" => compaction_status(st, em, &params["status"]["type"]),
            "_kiro.dev/session/update" => {
                kiro_handle_session_update(&mut self.state, st, em, &params["update"])
            }
            "_kiro.dev/metadata" => {
                if let Some(p) = params["contextUsagePercentage"].as_f64() {
                    em.context(p);
                }
                for m in params["meteringUsage"].as_array().into_iter().flatten() {
                    if m["unit"] == "credit" {
                        self.state.turn_credits += m["value"].as_f64().unwrap_or(0.0);
                    }
                }
            }
            _ => {}
        }
    }
}
