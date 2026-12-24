//! Terminal mode: run any CLI in a PTY and pass the output as is to the client's xterm.js.

use super::{AdapterCmd, StartSpec};
use crate::hub::Emitter;
use yi_proto::{SessionStatus, ToolKind};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Messages (`AdapterCmd::Send`) that arrive while the program is still starting are held until its output has been
/// quiet this long: a TUI typed into before it draws its input box drops or garbles the keys (the first message of a
/// new terminal-mode session, or a message that restarts an exited one)
const READY_QUIET: Duration = Duration::from_millis(1500);
/// Send anyway after this long, for programs that keep redrawing (spinners, clocks)
const READY_MAX: Duration = Duration::from_secs(20);
/// Pause between a bracketed paste and the Enter that submits it, so TUIs that time pastes don't take Enter as part of it
const PASTE_ENTER_DELAY: Duration = Duration::from_millis(150);

/// Whether the program is ready to be typed into, given the time since launch and since its last output
fn input_ready(since_start: Duration, since_output: Option<Duration>) -> bool {
    since_start >= READY_MAX || since_output.is_some_and(|q| q >= READY_QUIET && since_start >= READY_QUIET)
}

/// The bytes typing a message: as a bracketed paste when the program turned it on (multi-line text stays one message),
/// otherwise the raw text. Enter is sent separately
fn message_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if !bracketed {
        return text.as_bytes().to_vec();
    }
    // A paste-end marker inside the text would end the paste early
    let clean = text.replace("\x1b[201~", "");
    let mut out = b"\x1b[200~".to_vec();
    out.extend_from_slice(clean.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

/// Tracks the latest bracketed-paste mode switch in the output (`ESC[?2004h` / `ESC[?2004l`); a switch split across
/// two reads is missed, which only costs the paste wrapping
fn scan_bracketed(data: &[u8], cur: bool) -> bool {
    const ON: &[u8] = b"\x1b[?2004h";
    const OFF: &[u8] = b"\x1b[?2004l";
    let last = |pat: &[u8]| data.windows(pat.len()).rposition(|w| w == pat);
    match (last(ON), last(OFF)) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => cur,
    }
}

/// Launch arguments for interactive terminal mode (delegated to each agent's `AgentTerminal` impl).
pub fn interactive_args_with_registry(
    registry: &crate::agents::AgentRegistry,
    settings: &yi_proto::DaemonSettings,
    spec: &StartSpec,
) -> Vec<String> {
    let mut a: Vec<String> = if spec.tool == ToolKind::Shell && spec.agent.is_none() {
        let mut s = vec![];
        if let Some(c) = spec.command.as_ref().filter(|c| !c.trim().is_empty()) {
            if cfg!(windows) {
                s.extend(["-NoLogo".into(), "-Command".into(), c.clone()]);
            } else {
                s.extend(["-lc".into(), c.clone()]);
            }
        } else if !cfg!(windows) {
            s.push("-l".into());
        }
        s
    } else if let Some(agent_id) = spec
        .agent
        .clone()
        .or_else(|| yi_proto::AgentId::from_tool_kind(spec.tool, spec.acp_agent_id.as_deref()))
    {
        registry
            .resolve(&agent_id, settings)
            .and_then(|agent| agent.terminal().map(|t| t.interactive_args(spec)))
            .unwrap_or_default()
    } else {
        vec![]
    };
    a.extend(spec.extra_args.iter().cloned());
    a
}

/// Launch arguments for interactive terminal mode using a default built-in registry (convenience helper for tests).
#[cfg_attr(not(test), allow(dead_code))]
pub fn interactive_args(spec: &StartSpec) -> Vec<String> {
    let reg = crate::agents::AgentRegistry::new(false);
    let settings = yi_proto::DaemonSettings::default();
    interactive_args_with_registry(&reg, &settings, spec)
}

/// Merge resolved daemon env defaults with per-session `spec.env` / `spec.env_unset` for `tmux -e`,
/// ensuring account isolation unsets and explicit overrides always take precedence over defaults.
fn build_tmux_env(
    defaults: &[(OsString, OsString)],
    spec_env: &BTreeMap<String, String>,
    env_unset: &[String],
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in defaults {
        if let (Some(ks), Some(vs)) = (k.to_str(), v.to_str()) {
            if !env_unset.iter().any(|u| u == ks) {
                out.insert(ks.to_string(), vs.to_string());
            }
        }
    }
    for (k, v) in spec_env {
        out.insert(k.clone(), v.clone());
    }
    out
}

pub fn start_with_registry(
    registry: &crate::agents::AgentRegistry,
    settings: &yi_proto::DaemonSettings,
    spec: StartSpec,
    em: Emitter,
    mut rx: mpsc::UnboundedReceiver<AdapterCmd>,
) {
    let pty = native_pty_system();
    let pair = match pty.openpty(PtySize {
        rows: spec.rows.max(5),
        cols: spec.cols.max(20),
        pixel_width: 0,
        pixel_height: 0,
    }) {
        Ok(p) => p,
        Err(e) => return em.exited_coded(
            yi_proto::ErrorDetail::new("process.ptyCreateFailed").param("cause", e.to_string()),
            format!("Failed to create PTY: {e}"),
        ),
    };

    let args = interactive_args_with_registry(registry, settings, &spec);
    let program = spec.program.clone();
    let is_script = program
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
        .unwrap_or(false);
    let effective_defaults = crate::tools::effective_env_defaults();
    let tmux = spec.tmux.as_ref().and_then(|n| crate::tmux::program().map(|t| (t, n.clone())));
    let mut cmd = if let Some((t, name)) = &tmux {
        let tmux_env = build_tmux_env(&effective_defaults, &spec.env, &spec.env_unset);
        let (p, a) = crate::tmux::wrap_env(
            t,
            name,
            &spec.cwd.to_string_lossy(),
            &program.to_string_lossy(),
            &args,
            spec.cols.max(20),
            spec.rows.max(5),
            &tmux_env,
            &spec.env_unset,
        );
        let mut c = CommandBuilder::new(p);
        c.args(a);
        c
    } else if cfg!(windows) && is_script {
        let mut c = CommandBuilder::new("cmd");
        c.arg("/c");
        c.arg(&program);
        c
    } else {
        CommandBuilder::new(&program)
    };
    if tmux.is_none() {
        for a in &args {
            cmd.arg(a);
        }
    }
    for (k, v) in &effective_defaults {
        cmd.env(k, v);
    }
    cmd.cwd(&spec.cwd);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    for k in &spec.env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    let slave = pair.slave;
    let mut child = match crate::proctree::run_on_spawner(move || {
        let res = slave.spawn_command(cmd);
        drop(slave);
        res
    }) {
        Ok(c) => c,
        Err(e) => return em.exited_coded(
            yi_proto::ErrorDetail::new("process.spawnFailed")
                .param("program", program.display().to_string())
                .param("cause", e.to_string()),
            format!("Failed to start {}: {e}", program.display()),
        ),
    };
    let master = pair.master;
    let mut reader = match master.try_clone_reader() {
        Ok(r) => r,
        Err(e) => return em.exited_coded(
            yi_proto::ErrorDetail::new("process.ptyReadFailed").param("cause", e.to_string()),
            format!("PTY read failed: {e}"),
        ),
    };
    let mut writer = match master.take_writer() {
        Ok(w) => w,
        Err(e) => return em.exited_coded(
            yi_proto::ErrorDetail::new("process.ptyWriteFailed").param("cause", e.to_string()),
            format!("PTY write failed: {e}"),
        ),
    };
    let mut killer = child.clone_killer();
    em.status(SessionStatus::Running, None);

    // Agents whose interactive terminal wrapper spawns nested child processes tracked by PID lock
    // files opt into periodic process-tree sampling via `AgentTerminal::sample_process_tree`.
    let sampling = Arc::new(AtomicBool::new(spec.sample_process_tree));
    if sampling.load(Ordering::Relaxed) {
        let (em_p, on) = (em.clone(), sampling.clone());
        let root = child.process_id();
        let pane = tmux.as_ref().map(|(_, n)| n.clone());
        std::thread::spawn(move || {
            let waits = [3u64, 3, 4, 10, 20, 40, 80];
            let mut i = 0;
            while on.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(waits.get(i).copied().unwrap_or(120)));
                i += 1;
                if !on.load(Ordering::Relaxed) {
                    break;
                }
                let root = match &pane {
                    Some(n) => crate::tmux::pane_pid(n).map(|p| p as u32),
                    None => root,
                };
                if let Some(r) = root {
                    let mut pids = crate::proctree::descendants(r);
                    pids.push(r);
                    em_p.tool_pids(pids);
                }
            }
        });
    }

    // Reading output: blocking thread. It also records when output last came (ms since launch, 0 = none yet) and
    // whether the program has bracketed paste on, for sending messages
    let started = Instant::now();
    let last_out = Arc::new(AtomicU64::new(0));
    let bracketed = Arc::new(AtomicBool::new(false));
    let (last_out_r, bracketed_r) = (last_out.clone(), bracketed.clone());
    let em_r = em.clone();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        // Windows ConPTY sends ESC[6n at startup to query the cursor position and doesn't continue until it gets an answer.
        // With no client watching it would hang forever; and the query left in the terminal buffer gets answered again by xterm on reconnect replay,
        // typing the answer into the shell as keyboard input. So the first one is answered here and not forwarded to clients.
        let mut startup_dsr = cfg!(windows);
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    last_out_r.store((started.elapsed().as_millis() as u64).max(1), Ordering::Relaxed);
                    let b = bracketed_r.load(Ordering::Relaxed);
                    bracketed_r.store(scan_bracketed(&buf[..n], b), Ordering::Relaxed);
                    if startup_dsr {
                        if let Some(rest) = strip_first_dsr(&buf[..n]) {
                            startup_dsr = false;
                            let _ = reply_tx.send(b"\x1b[1;1R".to_vec());
                            if !rest.is_empty() {
                                em_r.pty_output(&rest);
                            }
                            continue;
                        }
                    }
                    em_r.pty_output(&buf[..n]);
                }
            }
        }
    });

    // Waiting for exit: blocking thread
    let em_w = em.clone();
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let status = child.wait();
        sampling.store(false, Ordering::Relaxed);
        let msg = match status {
            Ok(s) if s.success() => None,
            Ok(s) => Some(format!("Process exited with code {}", s.exit_code())),
            Err(e) => Some(format!("Failed to wait for process: {e}")),
        };
        // Give the reader thread a moment to push out the last output
        std::thread::sleep(std::time::Duration::from_millis(200));
        em_w.exited(msg);
        let _ = done_tx.send(());
    });

    tokio::spawn(async move {
        // Messages waiting for the program to be ready (see READY_QUIET); once ready it stays ready
        let mut pending: VecDeque<String> = VecDeque::new();
        let mut ready = false;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            if !ready {
                let out = last_out.load(Ordering::Relaxed);
                let since = started.elapsed();
                ready = input_ready(since, (out > 0).then(|| since.saturating_sub(Duration::from_millis(out))));
            }
            if ready {
                while let Some(text) = pending.pop_front() {
                    let paste = bracketed.load(Ordering::Relaxed);
                    let _ = writer.write_all(&message_bytes(&text, paste));
                    let _ = writer.flush();
                    if paste {
                        tokio::time::sleep(PASTE_ENTER_DELAY).await;
                    }
                    let _ = writer.write_all(b"\r");
                    let _ = writer.flush();
                }
            }
            tokio::select! {
                _ = &mut done_rx => break,
                _ = tick.tick(), if !ready && !pending.is_empty() => {}
                Some(r) = reply_rx.recv() => {
                    let _ = writer.write_all(&r);
                    let _ = writer.flush();
                }
                cmd = rx.recv() => match cmd {
                    Some(AdapterCmd::PtyInput(data)) => {
                        let _ = writer.write_all(&data);
                        let _ = writer.flush();
                    }
                    Some(AdapterCmd::PtyResize { cols, rows }) => {
                        let _ = master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
                    }
                    // Typed at the top of the loop, once the program is ready
                    Some(AdapterCmd::Send(p)) => pending.push_back(p.text),
                    Some(AdapterCmd::Interrupt) => {
                        let _ = writer.write_all(&[3]);
                        let _ = writer.flush();
                    }
                    Some(AdapterCmd::Kill) => {
                        // Ended by the user: the program in tmux ends too
                        if let Some((_, name)) = &tmux {
                            crate::tmux::kill(name);
                        }
                        let _ = killer.kill();
                        break;
                    }
                    None => {
                        let _ = killer.kill();
                        break;
                    }
                    Some(AdapterCmd::Permission { .. } | AdapterCmd::SetModel(_) | AdapterCmd::SetEffort(_) | AdapterCmd::SetModelConfig { .. } | AdapterCmd::SetPermissionMode(_) | AdapterCmd::StopTask(_)) => {}
                }
            }
        }
    });
}

/// Strip the first cursor position query (ESC[6n) from the data; None if there isn't one
fn strip_first_dsr(data: &[u8]) -> Option<Vec<u8>> {
    const DSR: &[u8] = b"\x1b[6n";
    let i = data.windows(DSR.len()).position(|w| w == DSR)?;
    let mut out = data[..i].to_vec();
    out.extend_from_slice(&data[i + DSR.len()..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{input_ready, message_bytes, scan_bracketed, strip_first_dsr};
    use std::time::Duration;

    #[test]
    fn ready_after_quiet_output_or_timeout() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        assert!(!input_ready(ms(500), None));
        assert!(!input_ready(s(5), None), "no output yet: keep waiting");
        assert!(!input_ready(s(5), Some(ms(300))), "still drawing");
        assert!(input_ready(s(5), Some(s(2))));
        assert!(!input_ready(ms(1000), Some(ms(1000))), "too soon after launch");
        assert!(input_ready(s(21), Some(ms(10))), "keeps redrawing: send anyway");
    }

    #[test]
    fn bracketed_paste() {
        assert_eq!(message_bytes("a\nb", false), b"a\nb");
        assert_eq!(message_bytes("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
        assert_eq!(message_bytes("x\x1b[201~y", true), b"\x1b[200~xy\x1b[201~");
        assert!(scan_bracketed(b"..\x1b[?2004h..", false));
        assert!(!scan_bracketed(b"\x1b[?2004h\x1b[?2004l", true));
        assert!(scan_bracketed(b"\x1b[?2004l\x1b[?2004h", false));
        assert!(scan_bracketed(b"plain", true));
    }

    #[test]
    fn strips_only_first_dsr() {
        assert_eq!(strip_first_dsr(b"\x1b[6n"), Some(vec![]));
        assert_eq!(strip_first_dsr(b"a\x1b[6nb\x1b[6n").as_deref(), Some(&b"ab\x1b[6n"[..]));
        assert_eq!(strip_first_dsr(b"plain"), None);
    }

    #[test]
    fn tmux_env_merges_effective_defaults_below_spec_overrides_and_unsets() {
        let defaults = vec![
            (std::ffi::OsString::from("PATH"), std::ffi::OsString::from("/opt/nvm/bin:/usr/bin")),
            (std::ffi::OsString::from("KEEP_ME"), std::ffi::OsString::from("from-login")),
            (std::ffi::OsString::from("DROP_ME"), std::ffi::OsString::from("host-secret")),
            (std::ffi::OsString::from("OVERRIDE_ME"), std::ffi::OsString::from("default-val")),
        ];
        let mut spec_env = std::collections::BTreeMap::new();
        spec_env.insert("OVERRIDE_ME".into(), "account-val".into());
        spec_env.insert("EXTRA".into(), "1".into());
        let env_unset = vec!["DROP_ME".into()];

        let merged = super::build_tmux_env(&defaults, &spec_env, &env_unset);
        assert_eq!(merged.get("PATH").map(String::as_str), Some("/opt/nvm/bin:/usr/bin"));
        assert_eq!(merged.get("KEEP_ME").map(String::as_str), Some("from-login"));
        assert!(!merged.contains_key("DROP_ME"), "env_unset must suppress hydrated defaults");
        assert_eq!(merged.get("OVERRIDE_ME").map(String::as_str), Some("account-val"));
        assert_eq!(merged.get("EXTRA").map(String::as_str), Some("1"));
    }

    #[test]
    fn codex_plan_args_use_on_request() {
        let spec = super::StartSpec {
            agent: Some(yi_proto::AgentId::builtin("codex")),
            tool: super::ToolKind::Codex,
            mode: yi_proto::SessionMode::Terminal,
            cwd: "/tmp".into(),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "plan".into(),
            command: None,
            program: "codex".into(),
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
            display_name: "Codex".into(),
            sample_process_tree: false,
        };
        assert_eq!(
            super::interactive_args(&spec),
            vec!["--sandbox", "read-only", "--ask-for-approval", "on-request"]
        );
    }
}
