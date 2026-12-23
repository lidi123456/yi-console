//! yi-agentd: the Yi Console daemon.
//!
//!   yi-agentd serve [-f]        start the daemon (-f runs in the foreground, logging to stderr)
//!   yi-agentd bridge [--local]  connect stdin/stdout to the local daemon, starting it if needed;
//!                            local clients pass --local, SSH remotes don't (the daemon uses this to restrict local-only methods)
//!   yi-agentd install|uninstall register/remove the autostart service
//!   yi-agentd status|stop|version
//!   yi-agentd relay setup <access link | wss://relay-address [--invite code] [--fp cert-fingerprint]>
//!   yi-agentd relay pair        generate a one-time pairing QR code (scan with a phone to connect, valid for 10 minutes)
//!   yi-agentd relay clients | revoke <id> | reset | disable

mod account_login;
mod accounts;
mod acp_agents;
mod adapters;
mod agents;
mod code_nav;
mod forge;
mod fsapi;
mod gitops;
mod worktree_config;
mod keyring;
mod tmux;
mod history;
mod hub;
mod install;
mod log;
mod bot_mcp;
mod browser;
mod capabilities;
mod clientmcp;
mod collab;
mod computer_use;
mod console_mcp;
mod guides;
mod mcp;
mod mcp_domain;
mod memory;
mod paths;
mod ports;
mod probe;
mod proctree;
mod provider_auth;
mod proxy;
mod statusline;
mod relay;
mod review_mcp;
mod review_service;
mod scheduler;
mod server;
mod session_mcp;
mod settings;
mod skills;
mod stats;
mod store;
mod tools;
mod toolupdate;
mod transport;
mod util;

use anyhow::Result;
use std::time::Duration;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // --home <dir> is the same as YI_CONSOLE_HOME. spawn_detached passes it on Windows, because processes started via WMI
    // don't inherit our environment; set it here, before any threads, so tool child processes inherit it too
    if let Some(i) = args.iter().position(|a| a == "--home") {
        if let Some(dir) = args.get(i + 1).cloned() {
            std::env::set_var("YI_CONSOLE_HOME", dir);
            args.drain(i..=i + 1);
        }
    }
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    let res = match cmd {
        "computer-use-mcp" => computer_use::proxy_main(&args[1..]),
        "browser-mcp" => browser::proxy_main(&args[1..]),
        "memory-mcp" => memory::proxy_main(&args[1..]),
        "session-mcp" => session_mcp::proxy_main(&args[1..]),
        "review-mcp" => review_mcp::proxy_main(&args[1..]),
        "console-mcp" => console_mcp::proxy_main(&args[1..]),
        "mcp" => console_mcp::external_proxy_main(&args[1..]),
        "bot-mcp" => bot_mcp::proxy_main(&args[1..]),
        "client-mcp" => clientmcp::proxy_main(&args[1..]),
        "serve" => serve(args.iter().any(|a| a == "-f" || a == "--foreground")),
        "bridge" => bridge(args.iter().any(|a| a == "--local")),
        "install" => install::install().map(|m| println!("{m}")),
        "uninstall" => install::uninstall().map(|m| println!("{m}")),
        "status" => {
            println!("{}", install::status());
            Ok(())
        }
        "stop" => {
            install::stop_running();
            Ok(())
        }
        "version" | "--version" | "-V" => {
            println!("yi-agentd {}", yi_proto::DAEMON_VERSION);
            Ok(())
        }
        "guide" => guides::cli_main(&args[1..]),
        "relay" => relay_cmd(&args[1..]),
        _ => {
            println!(
                "yi-agentd {}\n\nUsage:\n  yi-agentd serve [-f]\n  yi-agentd bridge\n  yi-agentd mcp [--principal <id>] [--client-name <name>] [--cwd <dir>] [--tier <t>] [--flat-tools]\n  yi-agentd install | uninstall | status | stop | version\n  yi-agentd guide list | get <name> [--topic <t>] [--full] | stub <name>\n  yi-agentd relay setup <yiconsole://relay?... access-link>\n  yi-agentd relay setup <wss://relay-address> [--invite code] [--fp fingerprint]\n  yi-agentd relay pair | clients | revoke <id> | reset | disable",
                yi_proto::DAEMON_VERSION
            );
            Ok(())
        }
    };
    if let Err(e) = res {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn relay_cmd(args: &[String]) -> Result<()> {
    const USAGE: &str = "Usage: yi-agentd relay setup <access-link | wss://relay-address [--invite code] [--fp fingerprint]> | pair | clients | revoke <id> | reset | disable";
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    match args.first().map(String::as_str) {
        Some("setup") => {
            let url = args.get(1).ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
            if opt("--token").is_some() || args.iter().any(|a| a == "--reset-key") {
                anyhow::bail!("--token and --reset-key have been removed: register with an invite (--invite or access link), and reset pairings with `yi-agentd relay reset`");
            }
            // An access link can also be given directly; address, fingerprint and invite code are all taken from it
            let c = if url.starts_with("yiconsole://") {
                let a = yi_link::RelayAccess::parse(url)?;
                relay::setup(&a.url, Some(&a.fp), &a.invite)?
            } else {
                relay::setup(url, opt("--fp").as_deref(), &opt("--invite").unwrap_or_default())?
            };
            println!("Relay configured: {}", c.url);
            // Make the running daemon reload its config
            install::stop_running();
            spawn_detached()?;
            println!("Daemon restarted. Run `yi-agentd relay pair` to generate a pairing QR code.");
            Ok(())
        }
        Some("pair") => {
            let r = daemon_call("relay.pairStart", serde_json::json!({}))?;
            let uri = r["uri"].as_str().unwrap_or("");
            println!("Scan the QR code below with the Yi Console app, or copy the pairing link (valid for 10 minutes, single use):\n");
            relay::print_qr(uri);
            println!("{uri}\n");
            if r["online"] != true {
                println!("Note: the daemon is not connected to the relay yet; pairing will complete once it connects.");
            }
            Ok(())
        }
        Some("clients") => {
            let r = daemon_call("relay.clients", serde_json::json!({}))?;
            let list = r.as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No paired devices");
            }
            for c in list {
                println!(
                    "{}  {}{}",
                    c["id"].as_str().unwrap_or(""),
                    c["name"].as_str().unwrap_or(""),
                    if c["online"] == true { "  (online)" } else { "" }
                );
            }
            Ok(())
        }
        Some("revoke") => {
            let id = args.get(1).ok_or_else(|| anyhow::anyhow!("Usage: yi-agentd relay revoke <device-id> (run `yi-agentd relay clients` to list)"))?;
            daemon_call("relay.revoke", serde_json::json!({ "id": id }))?;
            println!("Revoked {id}; its connection has been closed");
            Ok(())
        }
        Some("reset") => {
            daemon_call("relay.reset", serde_json::json!({}))?;
            println!("Cleared all pairings; previous pairing links and paired devices are now invalid");
            Ok(())
        }
        Some("disable") => {
            relay::disable()?;
            install::stop_running();
            spawn_detached()?;
            println!("Relay disabled");
            Ok(())
        }
        _ => {
            println!("{USAGE}");
            Ok(())
        }
    }
}

/// Call a method on the local daemon from the command line (starting it first if not running)
fn daemon_call(method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
    daemon_request(method, params, true, 30)
}

fn daemon_request(method: &str, params: serde_json::Value, start: bool, timeout_secs: u64) -> Result<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let mut conn = None;
        for i in 0..50 {
            match transport::connect().await {
                Ok(c) => {
                    conn = Some(c);
                    break;
                }
                Err(_) if !start && method == yi_proto::methods::COMPUTER_USE_MCP => {
                    anyhow::bail!("Cannot connect to daemon; please re-enable Computer Use")
                }
                Err(_) if !start && method == yi_proto::methods::BROWSER_USE_MCP => {
                    anyhow::bail!("Cannot connect to daemon; please re-enable AI Browser")
                }
                Err(_) if !start && method == yi_proto::methods::MEMORY_MCP => {
                    anyhow::bail!("Cannot connect to daemon; unable to access personal memory")
                }
                Err(_) if !start => anyhow::bail!("Cannot connect to daemon"),
                Err(_) if i == 0 => {
                    paths::ensure_base()?;
                    spawn_detached()?;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        let conn = conn.ok_or_else(|| anyhow::anyhow!("Cannot connect to daemon"))?;
        let (r, mut w) = tokio::io::split(conn);
        let req = serde_json::json!({"id": 1, "method": method, "params": params});
        w.write_all(format!("{req}\n").as_bytes()).await?;
        w.flush().await?;
        let mut lines = BufReader::new(r).lines();
        while let Some(line) = tokio::time::timeout(Duration::from_secs(timeout_secs), lines.next_line()).await?? {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
            if v["id"] != 1 {
                continue;
            }
            if let Some(m) = v["error"]["message"].as_str() {
                anyhow::bail!("{m}");
            }
            return Ok(v["result"].clone());
        }
        anyhow::bail!("Daemon did not respond")
    })
}

fn serve(foreground: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    let _ = bot_mcp::enable_child_subreaper();
    // When run directly, e.g. by login autostart (HKCU Run), Windows opens a window for console programs;
    // in that case restart ourselves hidden
    #[cfg(windows)]
    if !foreground && owns_console_window() {
        return spawn_detached();
    }
    paths::ensure_base()?;
    log::init(foreground);
    // Apply cached login-shell PATH (Unix) or registry PATH (Windows) synchronously while single-threaded
    // so process env mutation stays sound and pre-IPC bind remains sub-millisecond.
    let path_needs_bg_refresh = tools::init_path_fast();
    tools::mark_multithreaded();
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(4, 8))
        .unwrap_or(4);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()?;
    rt.block_on(async {
        // Take the socket / pipe first; until we own it, touch nothing (database, relay, resume timers)
        let listener = match transport::bind().await {
            Ok(l) => l,
            Err(e) => {
                // Nobody watches stderr when running in the background, so the reason goes to the log
                crate::warn!("listener failed, daemon exiting: {e:#}");
                return Err(e);
            }
        };
        if path_needs_bg_refresh {
            tools::start_fix_path_background();
        }
        let store = store::Store::open(&paths::db_path())?;
        let hub = hub::Hub::new(store, settings::load());
        hub.migrate_legacy_persistent_profile();
        info!("yi-agentd {} starting, pid {}", yi_proto::DAEMON_VERSION, std::process::id());
        let bots = match yi_bots::start(std::sync::Arc::new(bot_mcp::HubBotBackend(hub.clone()))) {
            Ok(engine) => {
                hub.attach_bots(engine.clone());
                let mut bus = hub.bus.subscribe();
                let obs = engine.clone();
                tokio::spawn(async move {
                    loop {
                        match bus.recv().await {
                            Ok(ob) => {
                                if matches!(
                                    ob.method,
                                    yi_proto::methods::EV_SESSION_UPDATED
                                        | yi_proto::methods::EV_SESSION_REMOVED
                                        | yi_proto::methods::EV_SESSION_EVENT
                                ) {
                                    obs.observe(ob.method, &ob.params);
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                obs.on_bus_lagged();
                                continue;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
                Some(engine)
            }
            Err(e) => {
                crate::warn!("bot engine failed to start: {e:#}");
                None
            }
        };
        tokio::spawn(relay::run(hub.clone()));
        {
            let hub_reattach = hub.clone();
            tokio::task::spawn_blocking(move || {
                hub_reattach.reattach_terminals();
            });
        }
        hub.arm_pending_resumes();
        scheduler::SessionScheduler::start(hub.clone());
        if hub.store.needs_kind_backfill() || hub.store.needs_user_search_backfill() {
            let hub_bf = hub.clone();
            tokio::spawn(async move {
                let mut aborted = false;
                if hub_bf.store.needs_kind_backfill() {
                    let mut cursor: Option<(String, i64)> = None;
                    loop {
                        let h = hub_bf.clone();
                        let cur_in = cursor.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            let mut cur = cur_in;
                            let more = h.store.backfill_event_kinds_batch(&mut cur, 2000)?;
                            Ok::<_, anyhow::Error>((more, cur))
                        })
                        .await;
                        match res {
                            Ok(Ok((true, next_cursor))) => {
                                cursor = next_cursor;
                            }
                            Ok(Ok((false, _))) => {
                                info!("events.kind background backfill complete");
                                break;
                            }
                            Ok(Err(e)) => {
                                crate::warn!("events.kind backfill failed: {e:#}");
                                aborted = true;
                                break;
                            }
                            Err(e) => {
                                crate::warn!("events.kind backfill task aborted: {e}");
                                aborted = true;
                                break;
                            }
                        }
                        tokio::select! {
                            _ = hub_bf.shutdown.notified() => {
                                aborted = true;
                                break;
                            }
                            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                        }
                    }
                }
                if !aborted
                    && !hub_bf.store.needs_kind_backfill()
                    && hub_bf.store.needs_user_search_backfill()
                {
                    let mut cursor: Option<(String, i64)> = None;
                    loop {
                        let h = hub_bf.clone();
                        let cur_in = cursor.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            let mut cur = cur_in;
                            let more = h.store.backfill_user_message_search_batch(&mut cur, 2000)?;
                            Ok::<_, anyhow::Error>((more, cur))
                        })
                        .await;
                        match res {
                            Ok(Ok((true, next_cursor))) => {
                                cursor = next_cursor;
                            }
                            Ok(Ok((false, _))) => {
                                info!("user_message_search background backfill complete");
                                break;
                            }
                            Ok(Err(e)) => {
                                crate::warn!("user_message_search backfill failed: {e:#}");
                                break;
                            }
                            Err(e) => {
                                crate::warn!("user_message_search backfill task aborted: {e}");
                                break;
                            }
                        }
                        tokio::select! {
                            _ = hub_bf.shutdown.notified() => break,
                            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                        }
                    }
                }
            });
        }
        {
            let hub = hub.clone();
            tokio::spawn(async move {
                let mut t = tokio::time::interval(Duration::from_secs(60));
                loop {
                    t.tick().await;
                    hub.release_idle();
                    hub.track_terminal_sessions().await;
                }
            });
        }
        let listen = transport::serve(listener, hub.clone());
        let term_sig = async {
            #[cfg(unix)]
            {
                if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    let _ = sig.recv().await;
                    return;
                }
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            r = listen => if let Err(e) = r {
                // Nobody watches stderr when running in the background, so the reason goes to the log
                crate::warn!("local connection lost, daemon exiting: {e:#}");
                return Err(e);
            },
            _ = hub.shutdown.notified() => info!("shutdown requested"),
            _ = tokio::signal::ctrl_c() => info!("interrupted"),
            _ = term_sig => info!("terminated (SIGTERM)"),
        }
        if let Some(engine) = bots {
            engine.shutdown();
        }
        hub.store.close_readers();
        // Leaving the select! dropped the listener: the socket is gone and the single-instance lock released
        Ok::<_, anyhow::Error>(())
    })?;
    // Don't wait for background tasks (dropping their JsonProc kills tool process trees; on Windows the job objects also go when we exit)
    rt.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

/// The current process owns a visible console window by itself (not running inside someone else's terminal).
/// Visibility must be checked: processes started by spawn_detached also own their console, just hidden; otherwise it would restart forever
#[cfg(windows)]
fn owns_console_window() -> bool {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    unsafe {
        let w = GetConsoleWindow();
        if w.is_null() || IsWindowVisible(w) == 0 {
            return false;
        }
        let mut pids = [0u32; 4];
        GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) == 1
    }
}

/// Start a `yi-agentd serve` in the background, detached from the current terminal/SSH session
pub fn spawn_detached() -> Result<()> {
    let exe = std::env::current_exe()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("serve")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn()?;
    }
    #[cfg(windows)]
    {
        // Processes started over SSH live in a job object and are killed with it when the session disconnects;
        // starting via WMI's Win32_Process.Create puts the process outside that job
        let mut cmdline = format!("\"{}\" serve", exe.display());
        // WMI processes get the user's registry environment, not ours: pass a custom data directory explicitly,
        // otherwise a test daemon would start on the real ~/.yi-console. Trailing backslashes would escape the closing quote
        if let Some(home) = std::env::var_os("YI_CONSOLE_HOME").filter(|v| !v.is_empty()) {
            cmdline.push_str(&format!(" --home \"{}\"", home.to_string_lossy().trim_end_matches('\\')));
        }
        let cmdline = cmdline.replace('\'', "''");
        // WMI opens a visible window for console programs by default; ShowWindow=0 hides it;
        // children inherit this hidden console and don't pop up their own windows (WMI doesn't accept CREATE_NO_WINDOW)
        let ps = format!(
            "$si = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{{ShowWindow=[uint16]0}}; \
             $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine='{cmdline}'; ProcessStartupInformation=$si}}; \
             exit $r.ReturnValue"
        );
        use std::os::windows::process::CommandExt;
        let st = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
            .creation_flags(0x0800_0000)
            .status()?;
        if !st.success() {
            anyhow::bail!("Failed to start daemon");
        }
    }
    Ok(())
}

/// stdin/stdout <-> local daemon. Without --local, first sends a remote marker line (see `BRIDGE_REMOTE_MARK`)
fn bridge(local: bool) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let conn = match transport::connect().await {
            Ok(c) => c,
            // The daemon is running but we lack permission to connect: starting another would just exit because the pipe name is taken
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => anyhow::bail!("{e}"),
            Err(_) => {
                paths::ensure_base()?;
                spawn_detached()?;
                let mut last = None;
                let mut got = None;
                for _ in 0..50 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    match transport::connect().await {
                        Ok(c) => {
                            got = Some(c);
                            break;
                        }
                        Err(e) => last = Some(e),
                    }
                }
                match got {
                    Some(c) => c,
                    None => anyhow::bail!("Unable to start daemon: {:?}", last),
                }
            }
        };
        let (r, mut w) = tokio::io::split(conn);
        if !local {
            use tokio::io::AsyncWriteExt;
            w.write_all(format!("{}\n", yi_proto::BRIDGE_REMOTE_MARK).as_bytes()).await?;
        }
        let mut stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        let up = async {
            let _ = tokio::io::copy(&mut stdin, &mut w).await;
        };
        let down = bridge_copy_buffered(r, stdout);
        tokio::select! { _ = up => {}, _ = down => {} }
        Ok::<(), anyhow::Error>(())
    })?;
    // The stdin reader thread is still blocked, and runtime shutdown would wait on it forever; once the daemon disconnects we must exit immediately
    // so the client notices and reconnects (reconnecting starts the daemon with the new yi-agentd)
    std::process::exit(0)
}

/// Copy bytes from daemon IPC to bridge stdout with 128 KiB read/write buffers.
/// Flushes `w` whenever `r` returns `Poll::Pending` (idle) or EOF, so multi-chunk bursts batch
/// without per-chunk flush overhead while binary tunnels (`port.connect`/`proxy.connect`) never
/// stall with unflushed bytes buffered in `BufWriter`.
async fn bridge_copy_buffered<R, W>(r: R, w: W)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use std::pin::Pin;
    use std::task::Poll;
    use tokio::io::{AsyncBufRead, AsyncWrite, BufReader, BufWriter};

    const BRIDGE_BUF_CAP: usize = 128 * 1024;
    let mut br = BufReader::with_capacity(BRIDGE_BUF_CAP, r);
    let mut bw = BufWriter::with_capacity(BRIDGE_BUF_CAP, w);
    let mut need_flush = false;

    let _ = std::future::poll_fn(|cx| loop {
        match Pin::new(&mut br).poll_fill_buf(cx) {
            Poll::Ready(Ok([])) => {
                if need_flush {
                    match Pin::new(&mut bw).poll_flush(cx) {
                        Poll::Ready(Ok(())) => return Poll::Ready(Ok::<(), std::io::Error>(())),
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                return Poll::Ready(Ok(()));
            }
            Poll::Ready(Ok(buf)) => {
                let n = match Pin::new(&mut bw).poll_write(cx, buf) {
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "bridge write zero",
                        )));
                    }
                    Poll::Ready(Ok(n)) => n,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                };
                Pin::new(&mut br).consume(n);
                need_flush = true;
            }
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Pending => {
                if need_flush {
                    match Pin::new(&mut bw).poll_flush(cx) {
                        Poll::Ready(Ok(())) => need_flush = false,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                return Poll::Pending;
            }
        }
    })
    .await;
}

#[cfg(test)]
mod bridge_tests {
    use super::bridge_copy_buffered;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

    /// Sink wrapper that caps every `poll_write` to `max_chunk` bytes (simulating a 64 KiB pipe short write).
    struct ShortWriter<W> {
        inner: W,
        max_chunk: usize,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for ShortWriter<W> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let cap = buf.len().min(self.max_chunk);
            Pin::new(&mut self.inner).poll_write(cx, &buf[..cap])
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn bridge_flushes_exact_128k_binary_frame_without_newline_on_short_write() {
        let (mut src_tx, src_rx) = tokio::io::duplex(256 * 1024);
        let (dst_tx, mut dst_rx) = tokio::io::duplex(256 * 1024);
        let short_dst = ShortWriter {
            inner: dst_tx,
            max_chunk: 64 * 1024,
        };

        let task = tokio::spawn(bridge_copy_buffered(src_rx, short_dst));

        // Send an exact 128 KiB binary frame with zero `0x0a` bytes, then keep `src_tx` open (idle),
        // mimicking a binary port/proxy tunnel waiting for the peer's response before sending more data.
        let payload = vec![0x42u8; 128 * 1024];
        src_tx.write_all(&payload).await.unwrap();

        let mut received = vec![0u8; payload.len()];
        tokio::time::timeout(Duration::from_secs(2), dst_rx.read_exact(&mut received))
            .await
            .expect("all 128 KiB must be flushed before src closes")
            .unwrap();
        assert_eq!(received, payload);

        drop(src_tx);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }
}
