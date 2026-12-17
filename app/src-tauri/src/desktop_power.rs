//! Desktop system tray, badge count, OS keep-awake assertions, and sleep/wake reconnect watchdog.

#[cfg(desktop)]
use std::sync::{Arc, Mutex};
#[cfg(all(desktop, any(target_os = "macos", target_os = "linux")))]
use tauri::Manager;

#[cfg(desktop)]
pub const TRAY_ID: &str = "yi-console-tray";

#[cfg(desktop)]
struct KeepAwakeState {
    enabled: bool,
    #[cfg(windows)]
    win_tx: Option<std::sync::mpsc::Sender<bool>>,
    #[cfg(target_os = "macos")]
    child: Option<std::process::Child>,
    #[cfg(target_os = "linux")]
    child: Option<(std::process::Child, Option<std::process::ChildStdin>)>,
}

#[cfg(desktop)]
static KEEP_AWAKE: std::sync::LazyLock<Mutex<KeepAwakeState>> = std::sync::LazyLock::new(|| {
    Mutex::new(KeepAwakeState {
        enabled: false,
        #[cfg(windows)]
        win_tx: None,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        child: None,
    })
});

#[cfg(all(desktop, windows))]
#[link(name = "kernel32")]
extern "system" {
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

#[cfg(all(desktop, windows))]
const ES_CONTINUOUS: u32 = 0x8000_0000;
#[cfg(all(desktop, windows))]
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

#[cfg(desktop)]
pub fn apply_keep_awake(enabled: bool) {
    let Ok(mut st) = KEEP_AWAKE.lock() else { return };
    if st.enabled == enabled {
        return;
    }
    st.enabled = enabled;
    #[cfg(windows)]
    {
        // SetThreadExecutionState is per-thread on Windows: pin all calls to one dedicated OS thread
        // so enabling and disabling always apply to the exact same thread.
        let tx = st.win_tx.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<bool>();
            let _ = std::thread::Builder::new()
                .name("yi-keep-awake".into())
                .spawn(move || {
                    while let Ok(on) = rx.recv() {
                        unsafe {
                            let flags = if on {
                                ES_CONTINUOUS | ES_SYSTEM_REQUIRED
                            } else {
                                ES_CONTINUOUS
                            };
                            SetThreadExecutionState(flags);
                        }
                    }
                    unsafe {
                        SetThreadExecutionState(ES_CONTINUOUS);
                    }
                });
            tx
        });
        let _ = tx.send(enabled);
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if enabled {
            let pid = std::process::id().to_string();
            if let Ok(c) = std::process::Command::new("/usr/bin/caffeinate")
                .args(["-i", "-s", "-w", &pid])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                st.child = Some(c);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some((mut c, stdin)) = st.child.take() {
            // Closing stdin lets `cat` exit on EOF so `systemd-inhibit` terminates cleanly without orphaning a child.
            drop(stdin);
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            loop {
                if c.try_wait().ok().flatten().is_some() {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    let _ = c.kill();
                    let _ = c.wait();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        if enabled {
            if let Ok(mut c) = std::process::Command::new("systemd-inhibit")
                .args([
                    "--what=sleep:idle",
                    "--who=YiConsole",
                    "--why=AI agent session running",
                    "--mode=block",
                    "cat",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                let stdin = c.stdin.take();
                st.child = Some((c, stdin));
            }
        }
    }
}

#[cfg(desktop)]
pub fn release_keep_awake() {
    apply_keep_awake(false);
}

#[cfg(desktop)]
pub fn setup_tray(app: &tauri::App) {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    use tauri::tray::TrayIconBuilder;
    #[cfg(not(target_os = "macos"))]
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};

    let Ok(show_item) = MenuItemBuilder::with_id("tray-show", "Show Yi Console").build(app) else {
        return;
    };
    let Ok(quit_item) = MenuItemBuilder::with_id("tray-quit", "Quit").build(app) else {
        return;
    };
    let Ok(menu) = MenuBuilder::new(app).items(&[&show_item, &quit_item]).build() else {
        return;
    };

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Yi Console")
        .menu(&menu)
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "tray-show" => crate::show_main(app),
            "tray-quit" => {
                crate::mark_quitting();
                release_keep_awake();
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            #[cfg(not(target_os = "macos"))]
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                crate::show_main(tray.app_handle());
            }
            #[cfg(target_os = "macos")]
            let _ = (tray, ev);
        });

    if let Some(icon) = app.default_window_icon() {
        // Keep full-color rendering on macOS until a dedicated monochrome transparent template PNG is bundled;
        // enabling `icon_as_template(true)` on the opaque rounded-rect app icon turns it into a solid block.
        builder = builder.icon(icon.clone());
    }
    let _ = builder.build(app);
}

/// Detect laptop sleep/hibernate on desktop by comparing wall-clock jump against monotonic tick duration.
#[cfg(desktop)]
pub fn spawn_sleep_resume_watcher(hub: Arc<yi_client::api::ClientHub>) {
    tauri::async_runtime::spawn(async move {
        let mut last_wall = std::time::SystemTime::now();
        let mut last_mono = std::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            let now_wall = std::time::SystemTime::now();
            let now_mono = std::time::Instant::now();
            let mono_secs = now_mono.duration_since(last_mono).as_secs();
            let wall_secs = now_wall.duration_since(last_wall).map(|d| d.as_secs()).unwrap_or(0);
            last_wall = now_wall;
            last_mono = now_mono;
            if wall_secs > mono_secs.saturating_add(20) {
                let gap = wall_secs.saturating_sub(mono_secs).max(20);
                crate::diagnostics::log_event("power.wakeDetected", &format!("gap_secs={gap}"));
                hub.on_foreground_resume(gap);
            }
        }
    });
}

#[tauri::command]
pub async fn set_keep_awake(enabled: bool) -> Result<bool, crate::HubCallError> {
    #[cfg(desktop)]
    {
        apply_keep_awake(enabled);
        Ok(enabled)
    }
    #[cfg(not(desktop))]
    {
        let _ = enabled;
        Ok(false)
    }
}

#[tauri::command]
pub async fn set_tray_badge(
    app: tauri::AppHandle,
    attention: u32,
    running: u32,
    unread: u32,
) -> Result<(), crate::HubCallError> {
    #[cfg(desktop)]
    {
        let mut parts = Vec::new();
        if attention > 0 {
            parts.push(format!("{attention} waiting"));
        }
        if running > 0 {
            parts.push(format!("{running} running"));
        }
        if unread > 0 {
            parts.push(format!("{unread} unread"));
        }
        let tip = if parts.is_empty() {
            "Yi Console".to_string()
        } else {
            format!("Yi Console — {}", parts.join(" · "))
        };
        if let Some(tray) = app.tray_by_id(TRAY_ID) {
            let _ = tray.set_tooltip(Some(&tip));
            #[cfg(target_os = "macos")]
            {
                let label = if attention > 0 {
                    Some(format!("{attention}"))
                } else {
                    None
                };
                let _ = tray.set_title(label.as_deref());
            }
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let badge = attention.saturating_add(unread);
            if let Some(w) = app.get_webview_window("main") {
                let count = if badge > 0 { Some(badge.min(999) as i64) } else { None };
                let _ = w.set_badge_count(count);
            }
        }
    }
    #[cfg(not(desktop))]
    {
        let _ = (app, attention, running, unread);
    }
    Ok(())
}
