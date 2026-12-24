//! Finding and starting Chrome. Arguments and the `DevToolsActivePort` handshake follow agent-browser's
//! `cdp/chrome.rs` (Apache-2.0, Copyright Vercel, Inc.).

use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

pub const DEFAULT_VIEWPORT: (u32, u32) = (1280, 720);
/// Device scale factor of a headless browser with `hi_dpi`
pub const HI_DPI_SCALE: u32 = 2;

/// Spawn a `tokio::process::Command` from a dedicated immortal OS thread on Linux so long-lived
/// children (`Xvfb`, browser processes, or wrappers using `PR_SET_PDEATHSIG`) are never tied to
/// an ephemeral Tokio worker or blocking pool thread. Pass-through on non-Linux platforms.
fn spawn_tokio(mut cmd: Command) -> std::io::Result<Child> {
    #[cfg(target_os = "linux")]
    {
        use std::sync::{mpsc, Mutex, OnceLock};
        type Job = Box<dyn FnOnce() + Send + 'static>;
        static TX: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
        let tx = TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("yi-browser-spawner".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .expect("failed to start Linux browser process spawner thread");
            Mutex::new(tx)
        });
        let handle = tokio::runtime::Handle::try_current().ok();
        let (done_tx, done_rx) =
            mpsc::sync_channel::<std::thread::Result<std::io::Result<Child>>>(1);
        let job: Job = Box::new(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _guard = handle.as_ref().map(tokio::runtime::Handle::enter);
                cmd.spawn()
            }));
            let _ = done_tx.send(res);
        });
        {
            let guard = tx.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .send(job)
                .expect("Linux browser process spawner thread unexpectedly exited");
        }
        match done_rx
            .recv()
            .expect("Linux browser process spawner thread dropped reply channel")
        {
            Ok(res) => res,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        cmd.spawn()
    }
}

/// Extract `<string>...</string>` immediately following `<key>{key}</key>` in an XML Info.plist.
#[cfg(any(target_os = "macos", test))]
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let idx = plist.find(&marker)?;
    let rest = &plist[idx + marker.len()..];
    let after = rest.trim_start().strip_prefix("<string>")?;
    let e = after.find("</string>")?;
    let val = after[..e].trim();
    (!val.is_empty()).then(|| val.to_string())
}

/// Resolve a macOS `.app` bundle directory (e.g. `/Applications/Google Chrome.app`) to its Mach-O executable
/// inside `Contents/MacOS/`. Returns `None` if not a `.app` directory or no executable is found.
#[cfg(any(target_os = "macos", test))]
fn resolve_macos_app_executable(p: &Path) -> Option<PathBuf> {
    let is_app = p
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("app"));
    if !is_app || !p.is_dir() {
        return None;
    }
    let macos_dir = p.join("Contents").join("MacOS");
    if !macos_dir.is_dir() {
        return None;
    }
    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
        let direct = macos_dir.join(stem);
        if direct.is_file() {
            return Some(direct);
        }
    }
    // Check CFBundleExecutable in Info.plist if the binary name differs from the .app bundle name
    if let Ok(plist) = std::fs::read_to_string(p.join("Contents").join("Info.plist")) {
        if let Some(bin) = plist_string(&plist, "CFBundleExecutable") {
            let cand = macos_dir.join(bin);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    // Fallback: first regular file in Contents/MacOS
    std::fs::read_dir(&macos_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|cand| cand.is_file())
}

/// The browser to use: an explicit path if it exists, else the first known Chrome / Edge / Chromium install
pub fn find_browser(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        #[cfg(target_os = "macos")]
        if let Some(exe) = resolve_macos_app_executable(p) {
            return Some(exe);
        }
        return None;
    }
    candidates().into_iter().find(|p| p.is_file()).or_else(test_caches)
}

fn candidates() -> Vec<PathBuf> {
    let mut out = vec![];
    #[cfg(windows)]
    {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        for base in [env("LOCALAPPDATA"), env("ProgramFiles"), env("ProgramFiles(x86)")].into_iter().flatten() {
            out.push(base.join(r"Google\Chrome\Application\chrome.exe"));
        }
        // Fall back to Microsoft Edge on Windows when Chrome is not installed
        for base in [env("ProgramFiles(x86)"), env("ProgramFiles"), env("LOCALAPPDATA")].into_iter().flatten() {
            out.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(h) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(h).join("Applications"));
        }
        for r in roots {
            out.push(r.join("Google Chrome.app/Contents/MacOS/Google Chrome"));
            out.push(r.join("Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary"));
            out.push(r.join("Chromium.app/Contents/MacOS/Chromium"));
            out.push(r.join("Microsoft Edge.app/Contents/MacOS/Microsoft Edge"));
            out.push(r.join("Brave Browser.app/Contents/MacOS/Brave Browser"));
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        for name in ["google-chrome", "chromium", "chromium-browser"] {
            for dir in std::env::split_paths(&path) {
                out.push(dir.join(name));
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for name in ["google-chrome", "google-chrome-stable", "chromium-browser", "chromium", "microsoft-edge"] {
            for dir in std::env::split_paths(&path) {
                out.push(dir.join(name));
            }
        }
    }
    // A daemon started by systemd or a desktop launcher may have a trimmed PATH
    #[cfg(all(unix, not(target_os = "macos")))]
    for p in ["/opt/google/chrome/chrome", "/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser", "/snap/bin/chromium", "/opt/microsoft/msedge/msedge"] {
        out.push(PathBuf::from(p));
    }
    out
}

/// Chrome for Testing / Chromium downloaded by Playwright or Puppeteer
fn test_caches() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)?;
    let mut roots = vec![home.join(".cache").join("puppeteer").join("chrome")];
    #[cfg(windows)]
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(l).join("ms-playwright"));
    }
    #[cfg(target_os = "macos")]
    roots.push(home.join("Library/Caches/ms-playwright"));
    #[cfg(all(unix, not(target_os = "macos")))]
    roots.push(home.join(".cache/ms-playwright"));
    let exe: &[&str] = if cfg!(windows) {
        &["chrome-win64/chrome.exe", "chrome-win/chrome.exe"]
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            &[
                "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
            ]
        } else {
            &[
                "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
            ]
        }
    } else {
        &["chrome-linux64/chrome", "chrome-linux/chrome"]
    };
    for root in roots {
        let Ok(dirs) = std::fs::read_dir(&root) else { continue };
        let mut dirs: Vec<_> = dirs.filter_map(|d| d.ok()).map(|d| d.path()).filter(|p| p.is_dir()).collect();
        // Newest version first (directory names end in a version / revision)
        dirs.sort();
        for d in dirs.iter().rev() {
            if let Some(p) = exe.iter().map(|e| d.join(e)).find(|p| p.is_file()) {
                return Some(p);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub executable: PathBuf,
    pub profile_dir: PathBuf,
    pub headless: bool,
    pub viewport: (u32, u32),
    /// Raw extra switches (tests)
    pub extra_args: Vec<String>,
    /// Hosts pages may reach (`example.com`, `*.example.com`); empty: no limit
    pub allowed_domains: Vec<String>,
    /// Where downloads go; None refuses them
    pub download_dir: Option<PathBuf>,
    /// Extra environment for the browser process (DISPLAY of a private X server)
    pub env: Vec<(String, String)>,
    /// Accept invalid certificates everywhere (a host setting); localhost always accepts them
    pub ignore_https_errors: bool,
    /// Headless only: render at `HI_DPI_SCALE`
    pub hi_dpi: bool,
}

impl LaunchOptions {
    pub fn new(executable: PathBuf, profile_dir: PathBuf, headless: bool) -> Self {
        Self { executable, profile_dir, headless, viewport: DEFAULT_VIEWPORT, extra_args: vec![], allowed_domains: vec![], download_dir: None, env: vec![], ignore_https_errors: false, hi_dpi: false }
    }
}

/// Whether a headed browser can open a window here without a private X server
pub fn has_display() -> bool {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty())
    }
    #[cfg(target_os = "macos")]
    {
        // Headless SSH sessions without an active Aqua console session cannot open a headed Chrome window
        use std::os::unix::fs::MetadataExt;
        let console_uid = std::fs::metadata("/dev/console").ok().map(|m| m.uid());
        let me = std::env::var("UID")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .or_else(|| {
                std::fs::metadata(std::env::var_os("HOME")?).ok().map(|m| m.uid())
            });
        match (console_uid, me) {
            (Some(c), Some(u)) => c == u,
            _ => true,
        }
    }
    #[cfg(windows)]
    true
}

/// Linux without a display: start a private Xvfb server dedicated to this browser. Returns the server
/// and its DISPLAY, or None when there is a display already
pub async fn private_display(o: &LaunchOptions, prepare: &(dyn Fn(&mut Command) + Sync)) -> Result<Option<(Child, String)>> {
    if has_display() {
        return Ok(None);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let exe = std::env::split_paths(&path).map(|d| d.join("Xvfb")).find(|p| p.is_file()).ok_or_else(|| anyhow!("No graphical display or Xvfb found on this host; cannot open browser in headed mode"))?;
        let mut cmd = Command::new(exe);
        // -displayfd: the server picks a free display number and writes it to stdout
        cmd.args(["-displayfd", "1", "-screen", "0", &format!("{}x{}x24", o.viewport.0, o.viewport.1), "-nolisten", "tcp"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        prepare(&mut cmd);
        let mut child = spawn_tokio(cmd).map_err(|e| anyhow!("Failed to start Xvfb: {e}"))?;
        let out = child.stdout.take().ok_or_else(|| anyhow!("Xvfb produced no output"))?;
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(out).lines();
        let n = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await.map_err(|_| anyhow!("Timed out waiting for Xvfb to start"))??;
        let n = n.unwrap_or_default().trim().to_string();
        if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
            let _ = child.kill().await;
            bail!("Xvfb did not report a display number");
        }
        Ok(Some((child, format!(":{n}"))))
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let _ = (o, prepare);
        Ok(None)
    }
}

/// How the CDP client connects to the launched Chrome/Chromium process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CdpTransport {
    /// Prefer `--remote-debugging-pipe` on Unix (no loopback TCP port); fall back to TCP WebSocket
    /// on Windows or when pipe launch/handshake fails.
    #[default]
    Auto,
    /// Require `--remote-debugging-pipe` over FD 3 / FD 4 (Unix only).
    Pipe,
    /// Use `--remote-debugging-port=0` with `DevToolsActivePort` over loopback WebSocket.
    Tcp,
}

impl CdpTransport {
    /// Whether `--remote-debugging-pipe` is supported on this target platform.
    pub const fn is_pipe_supported() -> bool {
        cfg!(unix)
    }
}

pub fn build_args(o: &LaunchOptions) -> Vec<String> {
    build_args_for_transport(o, CdpTransport::Tcp)
}

pub fn build_args_for_transport(o: &LaunchOptions, transport: CdpTransport) -> Vec<String> {
    let debug_flag = match transport {
        CdpTransport::Pipe => "--remote-debugging-pipe",
        CdpTransport::Tcp => "--remote-debugging-port=0",
        CdpTransport::Auto => {
            if cfg!(unix) {
                "--remote-debugging-pipe"
            } else {
                "--remote-debugging-port=0"
            }
        }
    };
    let mut a: Vec<String> = [
        debug_flag,
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-backgrounding-occluded-windows",
        // Keep full-speed timers in background tabs when the AI returns to an earlier tab
        "--disable-renderer-backgrounding",
        "--disable-background-timer-throttling",
        // No "Restore pages?" bubble over the page after a crash of a kept profile
        "--hide-crash-restore-bubble",
        "--disable-session-crashed-bubble",
        // Dev servers on localhost with self-signed certificates (Vite / Next https, mkcert)
        "--allow-insecure-localhost",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-hang-monitor",
        "--disable-popup-blocking",
        "--disable-prompt-on-repost",
        "--disable-sync",
        "--disable-features=Translate",
        "--metrics-recording-only",
        "--password-store=basic",
        "--use-mock-keychain",
    ]
    .map(String::from)
    .to_vec();
    if o.headless {
        a.push("--headless=new".into());
        a.push("--hide-scrollbars".into());
        a.push("--enable-unsafe-swiftshader".into());
        if o.hi_dpi {
            // Render at 2x so the live view stays sharp on high-DPI screens; layout is unchanged (CSS pixels),
            // and AI screenshots are scaled back to CSS pixel size
            a.push(format!("--force-device-scale-factor={HI_DPI_SCALE}"));
        }
    }
    if o.ignore_https_errors {
        a.push("--ignore-certificate-errors".into());
    }
    if !o.allowed_domains.is_empty() {
        // WebRTC could reach any host over UDP; the page script removes RTCPeerConnection too
        a.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into());
    }
    a.push(format!("--window-size={},{}", o.viewport.0, o.viewport.1));
    a.push(format!("--user-data-dir={}", o.profile_dir.display()));
    a.extend(o.extra_args.iter().cloned());
    if needs_no_sandbox() {
        a.push("--no-sandbox".into());
    }
    if small_dev_shm() {
        a.push("--disable-dev-shm-usage".into());
    }
    // The first tab: blank, so nothing loads before we attach
    a.push("about:blank".into());
    a
}

/// Chrome's sandbox can't start as root or inside most containers
fn needs_no_sandbox() -> bool {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let root = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("Uid:")).map(|l| l.split_whitespace().nth(1) == Some("0")))
            .unwrap_or(false);
        root || Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists()
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    false
}

fn small_dev_shm() -> bool {
    #[cfg(target_os = "linux")]
    {
        // statvfs would need libc; Docker's default is 64 MiB, which /proc/mounts shows as size=65536k
        std::fs::read_to_string("/proc/mounts")
            .ok()
            .and_then(|m| m.lines().find(|l| l.split_whitespace().nth(1) == Some("/dev/shm")).map(String::from))
            .and_then(|l| l.split("size=").nth(1).map(|s| s.split([',', ' ']).next().unwrap_or("").to_string()))
            .and_then(|s| s.strip_suffix('k').and_then(|n| n.parse::<u64>().ok()))
            .is_some_and(|kb| kb < 512 * 1024)
    }
    #[cfg(not(target_os = "linux"))]
    false
}

/// Parse a Chromium 4-part version `major.minor.build.patch` (ignoring non-Chromium low major numbers).
fn parse_version_tuple(s: &str) -> Option<(u32, u32, u32, u32)> {
    let mut parts = s.split('.');
    let a: u32 = parts.next()?.parse().ok()?;
    let b: u32 = parts.next()?.parse().ok()?;
    let c: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || a < 70 {
        return None;
    }
    Some((a, b, c, d))
}

/// Find the first Chromium 4-part version token inside arbitrary text (manifests, `--version` output, plists).
fn extract_version_from_text(s: &str) -> Option<(u32, u32, u32, u32)> {
    s.split(|c: char| !c.is_ascii_digit() && c != '.')
        .filter_map(|tok| parse_version_tuple(tok.trim_matches('.')))
        .next()
}

/// Detect the active Chromium major version from sibling files/directories next to the executable
/// (Windows Chrome/Edge `VisualElementsManifest.xml` & `<ver>/` dirs, Chrome for Testing `<ver>.manifest`).
#[cfg(any(windows, test))]
fn detect_version_from_dir(exe: &Path) -> Option<u32> {
    let dir = exe.parent()?;
    // Chrome and Edge keep `<stem>.VisualElementsManifest.xml` pointing to the active version dir
    // even when multiple version folders exist during a staged update.
    if let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) {
        let visual_manifest = dir.join(format!("{stem}.VisualElementsManifest.xml"));
        if let Ok(xml) = std::fs::read_to_string(visual_manifest) {
            if let Some((major, ..)) = extract_version_from_text(&xml) {
                return Some(major);
            }
        }
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(u32, u32, u32, u32)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let cand = if let Some(stem) = name.strip_suffix(".manifest") {
            parse_version_tuple(stem)
        } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
            parse_version_tuple(name)
        } else {
            None
        };
        if let Some(ver) = cand {
            if best.is_none_or(|b| ver > b) {
                best = Some(ver);
            }
        }
    }
    best.map(|(major, ..)| major)
}

/// Detect the Chromium major version from a macOS `.app/Contents/Info.plist`.
#[cfg(any(target_os = "macos", test))]
fn detect_version_from_plist(exe: &Path) -> Option<u32> {
    let plist_path = exe.parent()?.parent()?.join("Info.plist");
    let plist = std::fs::read_to_string(plist_path).ok()?;
    let raw = plist_string(&plist, "CFBundleShortVersionString")?;
    extract_version_from_text(&raw).map(|(major, ..)| major)
}

#[cfg(unix)]
async fn run_version_command(exe: &Path) -> Option<u32> {
    let mut cmd = Command::new(exe);
    cmd.arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    extract_version_from_text(&text).map(|(major, ..)| major)
}

fn is_edge_executable(exe: &Path) -> bool {
    let matches_name = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                let low = n.to_ascii_lowercase();
                low.contains("msedge") || low.contains("microsoft-edge") || low.contains("microsoft edge")
            })
    };
    if matches_name(exe) {
        return true;
    }
    std::fs::canonicalize(exe).ok().is_some_and(|c| matches_name(&c))
}

fn host_ua_platform() -> &'static str {
    if cfg!(windows) {
        "Windows NT 10.0; Win64; x64"
    } else if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else {
        "X11; Linux x86_64"
    }
}

/// Reduced desktop User-Agent matching headed Chrome/Edge so `--headless=new` does not emit
/// `HeadlessChrome/...` (which corporate SSO/WAF gateways often drop with `ERR_EMPTY_RESPONSE`).
fn format_desktop_user_agent(platform_token: &str, major: u32, is_edge: bool) -> String {
    if is_edge {
        format!(
            "Mozilla/5.0 ({platform_token}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36 Edg/{major}.0.0.0"
        )
    } else {
        format!(
            "Mozilla/5.0 ({platform_token}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
        )
    }
}

async fn detect_headless_user_agent(exe: &Path) -> Option<String> {
    #[cfg(windows)]
    let major = detect_version_from_dir(exe).or_else(|| {
        let canon = std::fs::canonicalize(exe).ok()?;
        (canon != exe).then(|| detect_version_from_dir(&canon)).flatten()
    });
    #[cfg(target_os = "macos")]
    let major = {
        let from_plist = detect_version_from_plist(exe).or_else(|| {
            let canon = std::fs::canonicalize(exe).ok()?;
            (canon != exe).then(|| detect_version_from_plist(&canon)).flatten()
        });
        match from_plist {
            Some(m) => Some(m),
            None => run_version_command(exe).await,
        }
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let major = run_version_command(exe).await;
    let major = major?;
    Some(format_desktop_user_agent(host_ua_platform(), major, is_edge_executable(exe)))
}

pub(crate) fn has_user_agent_arg(args: &[String]) -> bool {
    args.iter().any(|a| a == "--user-agent" || a.starts_with("--user-agent="))
}

fn inject_user_agent(args: &mut Vec<String>, ua: &str) {
    if has_user_agent_arg(args) || ua.is_empty() {
        return;
    }
    let flag = format!("--user-agent={ua}");
    // Insert before the trailing initial URL (`about:blank`)
    if args.last().is_some_and(|a| !a.starts_with('-')) {
        args.insert(args.len() - 1, flag);
    } else {
        args.push(flag);
    }
}

/// Rolling tail of Chrome stderr lines kept for launch failure diagnostics.
pub(crate) type StderrTail = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

async fn prepare_args(o: &LaunchOptions, transport: CdpTransport) -> Vec<String> {
    let mut args = build_args_for_transport(o, transport);
    // Pass a clean desktop User-Agent at process launch in headless mode so every navigation
    // (including target="_blank" / window.open popups, redirects, iframes, and workers) sends
    // `Chrome/<major>.0.0.0` instead of `HeadlessChrome/...` while preserving native Sec-CH-UA.
    if o.headless && !has_user_agent_arg(&args) {
        if let Some(ua) = detect_headless_user_agent(&o.executable).await {
            inject_user_agent(&mut args, &ua);
        }
    }
    args
}

fn drain_stderr(child: &mut Child) -> StderrTail {
    // Chrome logs to stderr all the time: drain it so the pipe never fills, keeping the last lines for errors
    let tail: StderrTail = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    if let Some(e) = child.stderr.take() {
        let tail = tail.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(e).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut t = tail.lock().unwrap();
                t.push_back(line.chars().take(300).collect());
                if t.len() > 8 {
                    t.pop_front();
                }
            }
        });
    }
    tail
}

pub(crate) fn format_exit_error(status: std::process::ExitStatus, tail: &StderrTail) -> anyhow::Error {
    format_exit_message(&status.to_string(), tail)
}

fn format_exit_message(status: &str, tail: &StderrTail) -> anyhow::Error {
    let err = tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n");
    if err.contains("ProcessSingleton") || err.contains("profile appears to be in use") {
        return anyhow!("Browser profile directory is in use by another browser process");
    }
    anyhow!(
        "Browser exited right after launch ({status}){}",
        if err.is_empty() { String::new() } else { format!(": {err}") }
    )
}

#[cfg(any(unix, test))]
pub(crate) fn is_non_fallback_launch_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("in use by another browser process") || msg.starts_with("Failed to start browser ")
}

#[cfg(any(unix, test))]
pub(crate) fn should_fallback_to_tcp(transport: CdpTransport, pipe_err: &anyhow::Error) -> bool {
    transport == CdpTransport::Auto && !is_non_fallback_launch_error(pipe_err)
}

#[cfg(unix)]
mod unix_pipe {
    use std::ffi::c_int;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    /// Chrome reads inbound CDP commands from FD 3 under `--remote-debugging-pipe`.
    pub const CHROME_READ_FD: RawFd = 3;
    /// Chrome writes outbound CDP responses/events to FD 4 under `--remote-debugging-pipe`.
    pub const CHROME_WRITE_FD: RawFd = 4;

    // POSIX fcntl constants (identical on Linux and macOS/Darwin).
    const F_DUPFD: c_int = 0;
    const F_GETFD: c_int = 1;
    const F_SETFD: c_int = 2;
    const FD_CLOEXEC: c_int = 1;

    // Platform-specific atomic CLOEXEC constants for `pipe2` and `F_DUPFD_CLOEXEC`.
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64"
        )
    ))]
    const LINUX_O_CLOEXEC: c_int = 0o2000000;

    #[cfg(target_os = "linux")]
    const F_DUPFD_CLOEXEC: Option<c_int> = Some(1030);
    #[cfg(target_os = "macos")]
    const F_DUPFD_CLOEXEC: Option<c_int> = Some(67);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    const F_DUPFD_CLOEXEC: Option<c_int> = None;

    extern "C" {
        fn pipe(fds: *mut c_int) -> c_int;
        #[cfg(all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        ))]
        fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
        fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
        // Variadic signature matches POSIX `<fcntl.h>` (required for Apple Silicon aarch64 ABI).
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    fn retry_eintr(mut f: impl FnMut() -> c_int) -> io::Result<c_int> {
        loop {
            let rc = f();
            if rc != -1 {
                return Ok(rc);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    pub(super) fn set_cloexec(fd: RawFd, cloexec: bool) -> io::Result<()> {
        let flags = retry_eintr(|| unsafe { fcntl(fd, F_GETFD) })?;
        let next = if cloexec { flags | FD_CLOEXEC } else { flags & !FD_CLOEXEC };
        if next != flags {
            retry_eintr(|| unsafe { fcntl(fd, F_SETFD, next) })?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn is_cloexec(fd: RawFd) -> io::Result<bool> {
        let flags = retry_eintr(|| unsafe { fcntl(fd, F_GETFD) })?;
        Ok((flags & FD_CLOEXEC) != 0)
    }

    /// Ensure pipe FDs never occupy 0/1/2 (e.g., if a daemon started with closed stdio) so
    /// `Command`'s stdin/stdout/stderr redirection cannot clobber them before `pre_exec`.
    /// Prefers atomic `F_DUPFD_CLOEXEC` with fallback to `F_DUPFD` + `FD_CLOEXEC`.
    fn ensure_fd_above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
        let raw = fd.as_raw_fd();
        if raw >= CHROME_READ_FD {
            return Ok(fd);
        }
        if let Some(cmd) = F_DUPFD_CLOEXEC {
            match retry_eintr(|| unsafe { fcntl(raw, cmd, CHROME_READ_FD) }) {
                Ok(moved) => {
                    let moved_fd = unsafe { OwnedFd::from_raw_fd(moved) };
                    drop(fd);
                    return Ok(moved_fd);
                }
                Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
                    // Older kernel without F_DUPFD_CLOEXEC: fall back below.
                }
                Err(err) => return Err(err),
            }
        }
        let moved = retry_eintr(|| unsafe { fcntl(raw, F_DUPFD, CHROME_READ_FD) })?;
        let moved_fd = unsafe { OwnedFd::from_raw_fd(moved) };
        set_cloexec(moved, true)?;
        drop(fd);
        Ok(moved_fd)
    }

    /// Create an anonymous pipe with `FD_CLOEXEC` set on both ends and FDs >= 3.
    /// Uses atomic `pipe2(O_CLOEXEC)` on supported Linux architectures so concurrent
    /// `Command::spawn()` threads cannot inherit open pipe FDs.
    pub fn pipe_cloexec() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds: [c_int; 2] = [-1, -1];
        #[cfg(all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        ))]
        let cloexec_applied = {
            if unsafe { pipe2(fds.as_mut_ptr(), LINUX_O_CLOEXEC) } == 0 {
                true
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Unsupported || err.kind() == io::ErrorKind::InvalidInput {
                    if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    false
                } else {
                    return Err(err);
                }
            }
        };
        #[cfg(not(all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        )))]
        let cloexec_applied = {
            if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            false
        };

        // Wrap immediately so any error path closes both ends without leaking.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        if !cloexec_applied {
            set_cloexec(read_fd.as_raw_fd(), true)?;
            set_cloexec(write_fd.as_raw_fd(), true)?;
        }
        let read_fd = ensure_fd_above_stdio(read_fd)?;
        let write_fd = ensure_fd_above_stdio(write_fd)?;
        Ok((read_fd, write_fd))
    }

    /// Map `child_read` -> FD 3 and `child_write` -> FD 4 with `FD_CLOEXEC` cleared.
    ///
    /// Safe to call inside `Command::pre_exec` between `fork` and `exec`: uses only
    /// async-signal-safe POSIX calls (`dup2`, `close`, `fcntl`) and allocation-free `io::Error`.
    pub fn install_child_fds(child_read: RawFd, mut child_write: RawFd) -> io::Result<()> {
        if child_read == child_write {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }

        // Guard against clobbering `child_write` when it already occupies FD 3.
        if child_write == CHROME_READ_FD {
            child_write = retry_eintr(|| unsafe { fcntl(child_write, F_DUPFD, CHROME_WRITE_FD) })?;
        }

        if child_read == CHROME_READ_FD {
            // `dup2(3, 3)` is a POSIX no-op and does not clear `FD_CLOEXEC`.
            set_cloexec(CHROME_READ_FD, false)?;
        } else {
            retry_eintr(|| unsafe { dup2(child_read, CHROME_READ_FD) })?;
            let _ = unsafe { close(child_read) };
        }

        if child_write == CHROME_WRITE_FD {
            set_cloexec(CHROME_WRITE_FD, false)?;
        } else {
            retry_eintr(|| unsafe { dup2(child_write, CHROME_WRITE_FD) })?;
            let _ = unsafe { close(child_write) };
        }

        Ok(())
    }

    #[cfg(test)]
    pub(super) fn swap_fd3_and_fd4_for_test() -> io::Result<()> {
        let tmp = retry_eintr(|| unsafe { fcntl(CHROME_READ_FD, F_DUPFD, 5 as c_int) })?;
        retry_eintr(|| unsafe { dup2(CHROME_WRITE_FD, CHROME_READ_FD) })?;
        retry_eintr(|| unsafe { dup2(tmp, CHROME_WRITE_FD) })?;
        let _ = unsafe { close(tmp) };
        set_cloexec(CHROME_READ_FD, true)?;
        set_cloexec(CHROME_WRITE_FD, true)?;
        Ok(())
    }
}

/// A started Chrome and the browser WebSocket URL read from `DevToolsActivePort`
pub struct Spawned {
    pub child: Child,
    pub ws_url: String,
}

/// A started Chrome wired to `--remote-debugging-pipe` (FD 3 inbound commands, FD 4 outbound events/responses).
#[cfg(unix)]
pub struct SpawnedPipe {
    pub child: Child,
    /// Parent read end connected to Chrome's FD 4.
    pub reader: tokio::net::unix::pipe::Receiver,
    /// Parent write end connected to Chrome's FD 3.
    pub writer: tokio::net::unix::pipe::Sender,
    pub(crate) stderr_tail: StderrTail,
}

/// A started Chrome process together with its active CDP transport endpoint.
pub enum SpawnedTransport {
    Tcp(Spawned),
    #[cfg(unix)]
    Pipe(SpawnedPipe),
}

/// Start Chrome over TCP WebSocket (`--remote-debugging-port=0`). `prepare` runs on the command before
/// spawning (process group / job setup by the caller).
pub async fn spawn(o: &LaunchOptions, prepare: &(dyn Fn(&mut Command) + Sync)) -> Result<Spawned> {
    std::fs::create_dir_all(&o.profile_dir)?;
    // A file left by an earlier run would point at a dead port
    let port_file = o.profile_dir.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);
    let args = prepare_args(o, CdpTransport::Tcp).await;
    let mut cmd = Command::new(&o.executable);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &o.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console for the browser process
    prepare(&mut cmd);
    let mut child = spawn_tokio(cmd).map_err(|e| anyhow!("Failed to start browser {}: {e}", o.executable.display()))?;
    let tail = drain_stderr(&mut child);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            if let Some(url) = parse_port_file(&text) {
                return Ok(Spawned { child, ws_url: url });
            }
        }
        if let Some(status) = child.try_wait()? {
            tokio::time::sleep(Duration::from_millis(200)).await;
            return Err(format_exit_error(status, &tail));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = child.kill().await;
    bail!("Timed out waiting for browser to write DevToolsActivePort")
}

/// Start Chrome with `--remote-debugging-pipe` wired to FD 3 (commands) and FD 4 (responses/events).
#[cfg(unix)]
pub async fn spawn_pipe(o: &LaunchOptions, prepare: &(dyn Fn(&mut Command) + Sync)) -> Result<SpawnedPipe> {
    use std::os::fd::AsRawFd;

    std::fs::create_dir_all(&o.profile_dir)?;
    // Clear any stale port file from an earlier TCP run so tools don't mistake it for a live port.
    let _ = std::fs::remove_file(o.profile_dir.join("DevToolsActivePort"));
    let args = prepare_args(o, CdpTransport::Pipe).await;

    let (cmd_read, cmd_write) = unix_pipe::pipe_cloexec()
        .map_err(|e| anyhow!("Failed to create browser command pipe: {e}"))?;
    let (evt_read, evt_write) = unix_pipe::pipe_cloexec()
        .map_err(|e| anyhow!("Failed to create browser event pipe: {e}"))?;
    let child_read_raw = cmd_read.as_raw_fd();
    let child_write_raw = evt_write.as_raw_fd();

    let mut cmd = Command::new(&o.executable);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &o.env {
        cmd.env(k, v);
    }
    prepare(&mut cmd);
    // Safety: `install_child_fds` calls only async-signal-safe POSIX functions (`dup2`, `close`, `fcntl`)
    // and allocation-free OS error handling between `fork` and `exec`.
    unsafe {
        cmd.pre_exec(move || unix_pipe::install_child_fds(child_read_raw, child_write_raw));
    }

    let spawn_res = spawn_tokio(cmd);
    // Close child ends immediately in the parent so EOF propagates cleanly on browser exit.
    drop(cmd_read);
    drop(evt_write);

    let mut child = spawn_res.map_err(|e| anyhow!("Failed to start browser {}: {e}", o.executable.display()))?;
    let stderr_tail = drain_stderr(&mut child);

    let writer = match tokio::net::unix::pipe::Sender::from_owned_fd(cmd_write) {
        Ok(w) => w,
        Err(e) => {
            // Reap synchronously so SingletonLock is released before any Auto TCP fallback.
            let _ = child.kill().await;
            let _ = child.wait().await;
            bail!("Failed to initialize browser command pipe: {e}");
        }
    };
    let reader = match tokio::net::unix::pipe::Receiver::from_owned_fd(evt_read) {
        Ok(r) => r,
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            bail!("Failed to initialize browser event pipe: {e}");
        }
    };

    Ok(SpawnedPipe {
        child,
        reader,
        writer,
        stderr_tail,
    })
}

/// Start Chrome using the requested `CdpTransport` (with Unix pipe -> TCP fallback in `Auto` mode).
pub async fn spawn_with_transport(
    o: &LaunchOptions,
    transport: CdpTransport,
    prepare: &(dyn Fn(&mut Command) + Sync),
) -> Result<SpawnedTransport> {
    match transport {
        CdpTransport::Tcp => Ok(SpawnedTransport::Tcp(spawn(o, prepare).await?)),
        CdpTransport::Pipe => {
            #[cfg(unix)]
            {
                Ok(SpawnedTransport::Pipe(spawn_pipe(o, prepare).await?))
            }
            #[cfg(not(unix))]
            {
                bail!("CDP pipe transport (--remote-debugging-pipe) is only supported on Unix platforms");
            }
        }
        CdpTransport::Auto => {
            #[cfg(unix)]
            {
                match spawn_pipe(o, prepare).await {
                    Ok(pipe) => Ok(SpawnedTransport::Pipe(pipe)),
                    Err(e) if should_fallback_to_tcp(transport, &e) => {
                        eprintln!("[yi-browser] pipe spawn failed ({e:#}); falling back to TCP WebSocket");
                        Ok(SpawnedTransport::Tcp(spawn(o, prepare).await?))
                    }
                    Err(e) => Err(e),
                }
            }
            #[cfg(not(unix))]
            {
                Ok(SpawnedTransport::Tcp(spawn(o, prepare).await?))
            }
        }
    }
}

/// `DevToolsActivePort`: the port on the first line, the browser target path on the second
pub fn parse_port_file(text: &str) -> Option<String> {
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    (port > 0 && path.starts_with("/devtools/browser/")).then(|| format!("ws://127.0.0.1:{port}{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_file() {
        assert_eq!(parse_port_file("9222\n/devtools/browser/abc\n").as_deref(), Some("ws://127.0.0.1:9222/devtools/browser/abc"));
        assert_eq!(parse_port_file("9222\n"), None);
        assert_eq!(parse_port_file("x\n/devtools/browser/abc"), None);
        assert_eq!(parse_port_file("0\n/devtools/browser/abc"), None);
    }

    #[test]
    fn headless_args() {
        let o = LaunchOptions { viewport: (800, 600), ..LaunchOptions::new("chrome".into(), "/p".into(), true) };
        let a = build_args(&o);
        assert!(a.contains(&"--remote-debugging-port=0".to_string()));
        assert!(!a.iter().any(|x| x.starts_with("--remote-allow-origins")));
        assert!(a.contains(&"--headless=new".to_string()));
        assert!(!a.iter().any(|x| x.starts_with("--force-device-scale")));
        let sharp = build_args(&LaunchOptions { hi_dpi: true, ..o.clone() });
        assert!(sharp.contains(&"--force-device-scale-factor=2".to_string()));
        assert!(a.contains(&"--window-size=800,600".to_string()));
        assert_eq!(a.last().map(String::as_str), Some("about:blank"));
        let headed = build_args(&LaunchOptions { headless: false, ..o });
        assert!(!headed.iter().any(|x| x.starts_with("--headless") || x.starts_with("--force-device-scale")));
    }

    #[test]
    fn explicit_path_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("chrome");
        assert_eq!(find_browser(Some(&f)), None);
        std::fs::write(&f, b"").unwrap();
        assert_eq!(find_browser(Some(&f)), Some(f));
    }

    #[test]
    fn resolve_macos_app_executable_finds_bundle_binary() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Google Chrome.app");
        let exe = app.join("Contents/MacOS/Google Chrome");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(resolve_macos_app_executable(&app), Some(exe));

        // Info.plist CFBundleExecutable fallback when binary name differs from .app name
        let app2 = dir.path().join("CustomBrowser.app");
        let exe2 = app2.join("Contents/MacOS/real-bin");
        std::fs::create_dir_all(exe2.parent().unwrap()).unwrap();
        std::fs::write(&exe2, b"").unwrap();
        std::fs::write(
            app2.join("Contents/Info.plist"),
            "<plist><dict><key>CFBundleExecutable</key><string>real-bin</string></dict></plist>",
        )
        .unwrap();
        assert_eq!(resolve_macos_app_executable(&app2), Some(exe2));
    }

    #[test]
    fn headless_ua_version_detection_and_injection() {
        // Text extraction (Chrome/Edge/Chromium/Brave --version and VisualElementsManifest.xml)
        assert_eq!(extract_version_from_text("Google Chrome 134.0.6998.88"), Some((134, 0, 6998, 88)));
        assert_eq!(extract_version_from_text("Microsoft Edge 159.0.4402.72"), Some((159, 0, 4402, 72)));
        assert_eq!(extract_version_from_text("Brave Browser 134.1.76.74"), Some((134, 1, 76, 74)));
        assert_eq!(
            extract_version_from_text("Square150x150Logo='159.0.8154.108\\VisualElements\\Logo.png'"),
            Some((159, 0, 8154, 108))
        );
        assert_eq!(extract_version_from_text("foo 1.2.3.4 bar"), None);

        // Windows VisualElementsManifest.xml takes priority over older/staged version dirs
        let dir = tempfile::tempdir().unwrap();
        let edge = dir.path().join("msedge.exe");
        std::fs::write(&edge, b"").unwrap();
        std::fs::create_dir(dir.path().join("158.0.4370.61")).unwrap();
        std::fs::create_dir(dir.path().join("160.0.1000.1")).unwrap();
        std::fs::write(
            dir.path().join("msedge.VisualElementsManifest.xml"),
            "<VisualElements Square150x150Logo='159.0.4402.72\\VisualElements\\Logo.png'/>",
        )
        .unwrap();
        assert_eq!(detect_version_from_dir(&edge), Some(159));
        assert!(is_edge_executable(&edge));
        assert_eq!(
            format_desktop_user_agent("Windows NT 10.0; Win64; x64", 159, true),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36 Edg/159.0.0.0"
        );

        // Chrome for Testing / Playwright `.manifest` file next to chrome.exe
        let dir2 = tempfile::tempdir().unwrap();
        let chrome = dir2.path().join("chrome.exe");
        std::fs::write(&chrome, b"").unwrap();
        std::fs::write(dir2.path().join("153.0.8010.12.manifest"), b"").unwrap();
        assert_eq!(detect_version_from_dir(&chrome), Some(153));
        assert!(!is_edge_executable(&chrome));
        assert_eq!(
            format_desktop_user_agent("Windows NT 10.0; Win64; x64", 153, false),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36"
        );

        // macOS Info.plist CFBundleShortVersionString
        let dir3 = tempfile::tempdir().unwrap();
        let mac_bin = dir3.path().join("Google Chrome.app/Contents/MacOS/Google Chrome");
        std::fs::create_dir_all(mac_bin.parent().unwrap()).unwrap();
        std::fs::write(&mac_bin, b"").unwrap();
        std::fs::write(
            dir3.path().join("Google Chrome.app/Contents/Info.plist"),
            "<plist><dict><key>CFBundleShortVersionString</key><string>142.0.7100.55</string></dict></plist>",
        )
        .unwrap();
        assert_eq!(detect_version_from_plist(&mac_bin), Some(142));
        // plist_string must require an immediately adjacent <string> and never bleed into later keys
        assert_eq!(
            plist_string("<dict><key>A</key><string/><key>B</key><string>wrong</string></dict>", "A"),
            None
        );
        assert_eq!(
            plist_string("<dict><key>A</key>\n  <integer>1</integer><key>B</key><string>wrong</string></dict>", "A"),
            None
        );
        assert_eq!(
            plist_string("<dict><key>A</key>\n  <string>ok</string></dict>", "A").as_deref(),
            Some("ok")
        );

        // Injection places --user-agent before trailing about:blank and respects explicit overrides
        let mut args = build_args(&LaunchOptions::new("chrome".into(), "/p".into(), true));
        inject_user_agent(&mut args, "Mozilla/5.0 Chrome/159.0.0.0");
        assert_eq!(args.last().map(String::as_str), Some("about:blank"));
        assert_eq!(args[args.len() - 2], "--user-agent=Mozilla/5.0 Chrome/159.0.0.0");

        let mut custom = build_args(&LaunchOptions {
            extra_args: vec!["--user-agent=Custom/1.0".into()],
            ..LaunchOptions::new("chrome".into(), "/p".into(), true)
        });
        let before = custom.clone();
        inject_user_agent(&mut custom, "Mozilla/5.0 Chrome/159.0.0.0");
        assert_eq!(custom, before);
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::*;

    #[test]
    fn transport_args_switch_between_pipe_and_tcp() {
        let o = LaunchOptions::new("chrome".into(), "/p".into(), true);

        let tcp = build_args_for_transport(&o, CdpTransport::Tcp);
        assert!(tcp.contains(&"--remote-debugging-port=0".to_string()));
        assert!(!tcp.contains(&"--remote-debugging-pipe".to_string()));

        let pipe = build_args_for_transport(&o, CdpTransport::Pipe);
        assert!(pipe.contains(&"--remote-debugging-pipe".to_string()));
        assert!(!pipe.contains(&"--remote-debugging-port=0".to_string()));

        let auto = build_args_for_transport(&o, CdpTransport::Auto);
        if cfg!(unix) {
            assert!(auto.contains(&"--remote-debugging-pipe".to_string()));
            assert!(!auto.contains(&"--remote-debugging-port=0".to_string()));
        } else {
            assert!(auto.contains(&"--remote-debugging-port=0".to_string()));
            assert!(!auto.contains(&"--remote-debugging-pipe".to_string()));
        }

        // Legacy `build_args` keeps TCP flags for backwards compatibility.
        assert_eq!(build_args(&o), tcp);
        assert_eq!(CdpTransport::default(), CdpTransport::Auto);
        assert_eq!(CdpTransport::is_pipe_supported(), cfg!(unix));
    }

    #[test]
    fn format_exit_message_detects_profile_lock_and_tail() {
        let tail: StderrTail = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            "ERROR: ProcessSingleton: profile appears to be in use".to_string(),
        ])));
        let lock_err = format_exit_message("exit status: 21", &tail);
        assert!(lock_err.to_string().contains("in use by another browser process"));

        let tail2: StderrTail = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            "fatal: gpu init failed".to_string(),
        ])));
        let other_err = format_exit_message("exit status: 1", &tail2);
        assert!(other_err.to_string().contains("fatal: gpu init failed"));
    }

    #[test]
    fn non_fallback_launch_error_and_auto_fallback_classification() {
        let profile_busy = anyhow!("Browser profile directory is in use by another browser process");
        let missing_bin = anyhow!("Failed to start browser /nonexistent/chrome: No such file or directory");
        let handshake_err = anyhow!("Browser CDP pipe handshake failed");
        let flag_exit = anyhow!("Browser exited right after launch (exit status: 1): unknown flag --remote-debugging-pipe");
        let pipe_init = anyhow!("Failed to initialize browser command pipe: invalid fd");

        assert!(is_non_fallback_launch_error(&profile_busy));
        assert!(is_non_fallback_launch_error(&missing_bin));
        assert!(!is_non_fallback_launch_error(&handshake_err));
        assert!(!is_non_fallback_launch_error(&flag_exit));
        assert!(!is_non_fallback_launch_error(&pipe_init));

        assert!(!should_fallback_to_tcp(CdpTransport::Auto, &profile_busy));
        assert!(!should_fallback_to_tcp(CdpTransport::Auto, &missing_bin));
        assert!(should_fallback_to_tcp(CdpTransport::Auto, &handshake_err));
        assert!(should_fallback_to_tcp(CdpTransport::Auto, &flag_exit));
        assert!(should_fallback_to_tcp(CdpTransport::Auto, &pipe_init));
        assert!(!should_fallback_to_tcp(CdpTransport::Pipe, &handshake_err));
        assert!(!should_fallback_to_tcp(CdpTransport::Tcp, &handshake_err));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_spawn_does_not_fallback_on_missing_executable() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = LaunchOptions::new(
            dir.path().join("definitely-missing-chrome"),
            dir.path().join("profile"),
            true,
        );
        o.extra_args.push("--user-agent=Test/1.0".into());
        let none = |_: &mut Command| {};
        let err = match spawn_with_transport(&o, CdpTransport::Auto, &none).await {
            Ok(_) => panic!("expected missing executable to fail"),
            Err(e) => e,
        };
        assert!(err.to_string().starts_with("Failed to start browser "), "{err}");
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn pipe_transport_rejected_on_non_unix() {
        let dir = tempfile::tempdir().unwrap();
        let o = LaunchOptions::new("chrome.exe".into(), dir.path().to_path_buf(), true);
        let none = |_: &mut Command| {};
        let err = match spawn_with_transport(&o, CdpTransport::Pipe, &none).await {
            Ok(_) => panic!("expected pipe transport to be rejected on non-Unix"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("Unix"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_pipe_roundtrip_over_fd3_and_fd4() {
        use std::os::fd::AsRawFd;

        let (cmd_read, cmd_write) = unix_pipe::pipe_cloexec().unwrap();
        let (evt_read, evt_write) = unix_pipe::pipe_cloexec().unwrap();
        assert!(unix_pipe::is_cloexec(cmd_write.as_raw_fd()).unwrap());
        assert!(unix_pipe::is_cloexec(evt_read.as_raw_fd()).unwrap());
        assert!(cmd_read.as_raw_fd() >= unix_pipe::CHROME_READ_FD);
        assert!(evt_write.as_raw_fd() >= unix_pipe::CHROME_READ_FD);

        let child_read = cmd_read.as_raw_fd();
        let child_write = evt_write.as_raw_fd();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec cat <&3 >&4"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        unsafe {
            cmd.pre_exec(move || unix_pipe::install_child_fds(child_read, child_write));
        }

        let mut child = cmd.spawn().unwrap();
        drop(cmd_read);
        drop(evt_write);

        let writer = tokio::net::unix::pipe::Sender::from_owned_fd(cmd_write).unwrap();
        let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(evt_read).unwrap();

        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let cdp = crate::cdp::Cdp::connect_pipe(reader, writer, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .unwrap();

        // `cat <&3 >&4` echoes the NUL-delimited JSON request back with matching `"id": 1`.
        let res = cdp.call(None, "Test.pipeEcho", serde_json::json!({"ok": true})).await;
        assert!(res.is_ok(), "pipe roundtrip failed: {res:?}");

        // Dropping `cdp` closes the parent write end (FD 3); `cat` must see EOF and exit 0,
        // proving neither child pipe end was leaked in the parent process.
        drop(cdp);
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("child should exit once parent closes FD 3")
            .unwrap();
        assert!(status.success(), "unexpected child exit status: {status}");

        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.method, "Yi.disconnected");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_pipe_handles_fd3_fd4_same_and_swapped_collisions() {
        use std::os::fd::AsRawFd;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for swap_mode in [false, true] {
            let (cmd_read, cmd_write) = unix_pipe::pipe_cloexec().unwrap();
            let (evt_read, evt_write) = unix_pipe::pipe_cloexec().unwrap();
            let child_read = cmd_read.as_raw_fd();
            let child_write = evt_write.as_raw_fd();

            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "exec cat <&3 >&4"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            unsafe {
                cmd.pre_exec(move || {
                    // Place pipes onto FD 3/4 first, then exercise either same-FD CLOEXEC clearing
                    // (`install_child_fds(3, 4)`) or full swap collision (`install_child_fds(4, 3)`).
                    unix_pipe::install_child_fds(child_read, child_write)?;
                    if swap_mode {
                        unix_pipe::swap_fd3_and_fd4_for_test()?;
                        unix_pipe::install_child_fds(
                            unix_pipe::CHROME_WRITE_FD,
                            unix_pipe::CHROME_READ_FD,
                        )
                    } else {
                        unix_pipe::set_cloexec(unix_pipe::CHROME_READ_FD, true)?;
                        unix_pipe::set_cloexec(unix_pipe::CHROME_WRITE_FD, true)?;
                        unix_pipe::install_child_fds(
                            unix_pipe::CHROME_READ_FD,
                            unix_pipe::CHROME_WRITE_FD,
                        )
                    }
                });
            }

            let mut child = cmd.spawn().unwrap();
            drop(cmd_read);
            drop(evt_write);

            let mut writer = tokio::net::unix::pipe::Sender::from_owned_fd(cmd_write).unwrap();
            let mut reader = tokio::net::unix::pipe::Receiver::from_owned_fd(evt_read).unwrap();

            let payload = if swap_mode { b"swapped\0".as_slice() } else { b"inplace\0".as_slice() };
            writer.write_all(payload).await.unwrap();
            writer.flush().await.unwrap();
            drop(writer);

            let mut out = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut out))
                .await
                .expect("timed out reading echoed pipe bytes")
                .unwrap();
            assert_eq!(out, payload);

            let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("child should exit")
                .unwrap();
            assert!(status.success(), "swap_mode={swap_mode}, status={status}");
        }
    }
}
