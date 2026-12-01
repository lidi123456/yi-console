use super::State;
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use yi_proto::*;

/// Per-process Kiro state isolated from other ACP providers.
#[derive(Default)]
pub(super) struct KiroState {
    pub(super) turn_credits: f64,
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

