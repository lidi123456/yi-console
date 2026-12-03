use super::{flush, Pending, State};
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

/// Per-process Kiro state isolated from other ACP providers.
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
pub(super) fn kiro_steer_queued(st: &mut State, message_id: Option<&str>, content: Option<&str>) {
    let Some(mid) = message_id.filter(|s| !s.is_empty()) else {
        return;
    };
    if st.kiro.steers.iter().any(|s| s.message_id.as_deref() == Some(mid)) {
        return;
    }
    let idx = content
        .and_then(|c| {
            st.kiro
                .steers
                .iter()
                .position(|s| s.message_id.is_none() && s.prompt.text == c)
        })
        .or_else(|| st.kiro.steers.iter().position(|s| s.message_id.is_none()));
    if let Some(i) = idx {
        st.kiro.steers[i].message_id = Some(mid.to_string());
    }
}

/// Mark matching pending steers as injected into the running turn so they won't be re-sent at turn end.
pub(super) fn kiro_steer_injected(st: &mut State, em: &Emitter, ids: &[&str], content: Option<&str>) {
    if st.kiro.steers.is_empty() {
        return;
    }
    let before = st.kiro.steers.len();
    if !ids.is_empty() {
        let mut seen = HashSet::new();
        for &id in ids {
            if id.is_empty() || !seen.insert(id) {
                continue;
            }
            if let Some(pos) = st
                .kiro
                .steers
                .iter()
                .position(|s| s.message_id.as_deref() == Some(id))
            {
                st.kiro.steers.remove(pos);
            } else if let Some(pos) = content
                .and_then(|c| {
                    st.kiro
                        .steers
                        .iter()
                        .position(|s| s.message_id.is_none() && s.prompt.text == c)
                })
                .or_else(|| st.kiro.steers.iter().position(|s| s.message_id.is_none()))
            {
                // Injection arrived before Kiro's queued notice/RPC response attached `messageId`:
                // only consume unlabelled entries, never remove an entry tagged with a different id.
                st.kiro.steers.remove(pos);
            }
        }
    } else if let Some(pos) = content
        .and_then(|c| st.kiro.steers.iter().position(|s| s.prompt.text == c))
        .or_else(|| (!st.kiro.steers.is_empty()).then_some(0))
    {
        st.kiro.steers.remove(pos);
    }
    if st.kiro.steers.len() < before {
        flush(st, em);
    }
}

/// Handle Kiro v2's `_kiro.dev/session/update` notifications for steering lifecycle events.
pub(super) fn kiro_handle_session_update(st: &mut State, em: &Emitter, u: &Value) {
    match u["sessionUpdate"].as_str().unwrap_or("") {
        "AgentExecutionUserMessageQueued" => {
            kiro_steer_queued(st, u["messageId"].as_str(), u["content"].as_str());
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
            kiro_steer_injected(st, em, &ids, u["content"].as_str());
        }
        _ => {}
    }
}

/// Handle Kiro v3's `session/update` (`session_info_update`, `_meta.kiro.kind`) steering notices.
pub(super) fn kiro_handle_meta_steering(st: &mut State, em: &Emitter, kiro_meta: &Value) {
    match kiro_meta["kind"].as_str().unwrap_or("") {
        "steering_queued" => {
            kiro_steer_queued(st, kiro_meta["messageId"].as_str(), kiro_meta["content"].as_str());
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
            kiro_steer_injected(st, em, &ids, kiro_meta["content"].as_str());
        }
        _ => {}
    }
}

/// Clear any un-injected steers left in Kiro's steering buffer when a turn ends, moving them into
/// `st.queue` ordered by `send_seq` so they run as normal `session/prompt` turns after `_session/steer/clear`.
pub(super) fn kiro_recover_uninjected_steers(st: &mut State) -> Option<Value> {
    if st.kiro.steers.is_empty() {
        return None;
    }
    for entry in std::mem::take(&mut st.kiro.steers) {
        st.insert_queued(entry.send_seq, entry.prompt);
    }
    let sid = st.session_id.clone()?;
    st.kiro.clearing_steer = true;
    Some(st.req(Pending::SteerClear, "_session/steer/clear", json!({"sessionId": sid})))
}

/// Discard tracked Kiro steers on cancel/error and clear Kiro's steering buffer whenever any
/// `_session/steer` was written to stdin (whether already acked or still in flight) so cancelled
/// messages cannot linger in Kiro and leak into a later turn.
pub(super) fn kiro_discard_steers(st: &mut State) -> Option<Value> {
    let had_steers = !st.kiro.steers.is_empty()
        || st.pending.values().any(|p| matches!(p, Pending::Steer));
    st.kiro.steers.clear();
    if !had_steers {
        return None;
    }
    let sid = st.session_id.clone()?;
    st.kiro.clearing_steer = true;
    Some(st.req(Pending::SteerClear, "_session/steer/clear", json!({"sessionId": sid})))
}

/// Kiro's `_kiro.dev/compaction/status`: status.type is started, then completed (or failed)
pub(super) fn compaction_status(st: &mut State, em: &Emitter, kind: &Value) {
    let kind = kind.as_str().unwrap_or("");
    if kind == "started" {
        if st.compacting.is_none() {
            st.compacting = Some(now_ms());
            em.event(EventBody::Compact { phase: "start".into(), trigger: None, pre_tokens: None, post_tokens: None, duration_ms: None });
        }
        return;
    }
    // Any other status ends the compaction, so held messages are never stuck
    let Some(t0) = st.compacting.take() else { return };
    let ok = kind == "completed";
    if ok && st.memory_enabled {
        // Compaction may have summarized away the initial <yi-memory> block: re-arm a fresh snapshot
        if let Some(p) = em.memory_prompt_snapshot() {
            st.memory_notice = Some(format!("<system-reminder>\n{p}\n</system-reminder>"));
        }
    }
    em.event(EventBody::Compact {
        phase: if ok { "done" } else { "failed" }.into(),
        trigger: ok.then(|| if std::mem::take(&mut st.compact_manual) { "manual" } else { "auto" }.into()),
        pre_tokens: None,
        post_tokens: None,
        duration_ms: ok.then(|| (now_ms() - t0).max(0) as u64),
    });
}


/// Kiro writes ~/.kiro/sessions/cli/<id>.lock ({"pid":..,"started_at":..}) when it opens a session and deletes it on exit.
/// Returns the pid of the Kiro process holding this session's lock if it's still alive
pub(super) fn kiro_lock_holder(sid: &str) -> Option<u32> {
    if sid.is_empty() || sid.contains(['/', '\\', '.']) {
        return None;
    }
    let path = crate::paths::home().join(".kiro").join("sessions").join("cli").join(format!("{sid}.lock"));
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let pid = u32::try_from(v["pid"].as_u64()?).ok()?;
    (pid != std::process::id() && kiro_alive(pid)).then_some(pid)
}

/// The process still exists and is Kiro (the pid may have been reused by another program)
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

#[cfg(unix)]
fn kiro_alive(pid: u32) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // kill(pid, 0): the process exists (lacking permission to signal also counts as existing)
    let exists = unsafe { libc::kill(p, 0) == 0 } || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return false;
    }
    // On Linux also check the program name; on other systems, where it's unavailable, assume it is
    match std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        Ok(c) => c.to_lowercase().contains("kiro"),
        Err(_) => !std::path::Path::new("/proc/self").exists(),
    }
}


/// Kiro's `session/request_permission` `_meta.mcpToolIdentity {serverName, toolName}` as `mcp__{server}__{tool}`
pub(super) fn kiro_mcp_identity(params: &Value) -> Option<String> {
    let id = &params["_meta"]["mcpToolIdentity"];
    let server = id["serverName"].as_str().filter(|s| !s.is_empty())?;
    let tool = id["toolName"].as_str().filter(|s| !s.is_empty())?;
    Some(format!("mcp__{server}__{tool}"))
}

/// Parse Kiro's `_kiro.dev/commands/available` notification (filtering hidden/TUI-local commands)
/// and merge discovered local `.kiro/skills/*/SKILL.md` entries.
pub(super) fn parse_kiro_commands(params: &Value, cwd: &Path) -> Vec<SlashCommand> {
    parse_kiro_commands_with_home(params, cwd, &crate::paths::home())
}

pub(super) fn parse_kiro_commands_with_home(
    params: &Value,
    cwd: &Path,
    host_home: &Path,
) -> Vec<SlashCommand> {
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
    for skill in crate::skills::scan_tool_skills_with_home(ToolKind::Kiro, cwd, None, host_home) {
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

