//! Finding and starting Chrome. Arguments and the `DevToolsActivePort` handshake follow agent-browser's
//! `cdp/chrome.rs` (Apache-2.0, Copyright Vercel, Inc.).

use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

pub const DEFAULT_VIEWPORT: (u32, u32) = (1280, 720);
/// Device scale factor of a headless browser with `hi_dpi`
pub const HI_DPI_SCALE: u32 = 2;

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
        let mut child = cmd.spawn().map_err(|e| anyhow!("Failed to start Xvfb: {e}"))?;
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

pub fn build_args(o: &LaunchOptions) -> Vec<String> {
    let mut a: Vec<String> = [
        "--remote-debugging-port=0",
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

/// A started Chrome and the browser WebSocket URL read from `DevToolsActivePort`
pub struct Spawned {
    pub child: Child,
    pub ws_url: String,
}

/// Start Chrome. `prepare` runs on the command before spawning (process group / job setup by the caller)
pub async fn spawn(o: &LaunchOptions, prepare: &(dyn Fn(&mut Command) + Sync)) -> Result<Spawned> {
    std::fs::create_dir_all(&o.profile_dir)?;
    // A file left by an earlier run would point at a dead port
    let port_file = o.profile_dir.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);
    let mut args = build_args(o);
    // Pass a clean desktop User-Agent at process launch in headless mode so every navigation
    // (including target="_blank" / window.open popups, redirects, iframes, and workers) sends
    // `Chrome/<major>.0.0.0` instead of `HeadlessChrome/...` while preserving native Sec-CH-UA.
    if o.headless && !has_user_agent_arg(&args) {
        if let Some(ua) = detect_headless_user_agent(&o.executable).await {
            inject_user_agent(&mut args, &ua);
        }
    }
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
    let mut child = cmd.spawn().map_err(|e| anyhow!("Failed to start browser {}: {e}", o.executable.display()))?;
    // Chrome logs to stderr all the time: drain it so the pipe never fills, keeping the last lines for errors
    let tail = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<String>::new()));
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
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            if let Some(url) = parse_port_file(&text) {
                return Ok(Spawned { child, ws_url: url });
            }
        }
        if let Some(status) = child.try_wait()? {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let err = tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n");
            if err.contains("ProcessSingleton") || err.contains("profile appears to be in use") {
                bail!("Browser profile directory is in use by another browser process");
            }
            bail!("Browser exited right after launch ({status}){}", if err.is_empty() { String::new() } else { format!(": {err}") });
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = child.kill().await;
    bail!("Timed out waiting for browser to write DevToolsActivePort")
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
