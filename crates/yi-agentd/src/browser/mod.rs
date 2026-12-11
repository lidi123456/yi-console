//! The `yi_browser` MCP gateway: per-session Chrome driven through `yi-browser`, parallel to `computer_use`.
//!
//! The AI tool starts `yi-agentd browser-mcp --session <sid> --ticket-file <f>`, which relays MCP requests over local
//! IPC (`browserUse.mcp`, local peers only). The ticket binds to the first proxy and the AI tool that started it
//! (`proxy_access`), as for computer use. Each session with the browser on gets its own Chrome and profile, started on
//! the first tool call. Page text reaches the model inside nonce boundary markers; plan mode allows only reading and
//! navigation. Same-user processes can still reach Chrome's 127.0.0.1 debugging port directly (accepted, see
//! docs/proposals/browser.md 7.4).

use crate::computer_use::{process, proxy_access, ProxyAccess};
use crate::mcp::{run_stdio_proxy, tool_error, tool_ok, write_ticket_file, StdioProxyConfig};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use yi_browser::{Browser, CastConfig, Hooks, LaunchOptions, RawCookie};
use yi_proto::{error_codes, AppError, BrowserCookie, BrowserDownload, BrowserSettings, DaemonSettings, EventBody, ImageRef, ToolKind};

pub const SERVER: &str = "yi_browser";
pub const GUIDE_TOOL: &str = "browser_guide";
pub const CALL_TOOL: &str = "browser_call";
const TOP_LEVEL_TOOLS: &[&str] = &[GUIDE_TOOL, CALL_TOOL];

/// Top-level MCP tools exposed by `yi_browser` (`browser_guide` + `browser_call`; Kiro's trust list needs the names)
pub fn tool_names() -> impl Iterator<Item = &'static str> {
    TOP_LEVEL_TOOLS.iter().copied()
}

/// True for the 2-tool surface (`browser_guide` / `browser_call`) as well as legacy direct `browser_*` names.
pub fn is_known_tool(t: &str) -> bool {
    t == GUIDE_TOOL || t == CALL_TOOL || yi_browser::tool_names().any(|x| x == t)
}

fn normalize_browser_action(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    yi_browser::tool_names()
        .find(|&t| t == trimmed || t.strip_prefix("browser_") == Some(trimmed))
}

fn available_browser_actions_list() -> String {
    yi_browser::tool_names().collect::<Vec<_>>().join(", ")
}

fn browser_action_schema(canonical: &str) -> Option<Value> {
    yi_browser::tools()
        .into_iter()
        .find(|t| t["name"].as_str() == Some(canonical))
}

fn parse_browser_call(raw_args: &Value) -> std::result::Result<(&'static str, Value), Value> {
    let Some(raw_action) = raw_args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(tool_error(&format!(
            "Missing required `action` for `{CALL_TOOL}`. Available actions: {}. Call `{GUIDE_TOOL}` for schemas.",
            available_browser_actions_list()
        )));
    };
    if raw_action == GUIDE_TOOL {
        return Err(tool_error(
            "Call `browser_guide` directly instead of wrapping it in `browser_call`.",
        ));
    }
    let Some(canonical) = normalize_browser_action(raw_action) else {
        return Err(tool_error(&format!(
            "Unknown browser action `{raw_action}` for `{CALL_TOOL}`. Available actions: {}. Call `{GUIDE_TOOL}` for schemas.",
            available_browser_actions_list()
        )));
    };
    let mut inner = match raw_args.get("args") {
        None | Some(Value::Null) => {
            let mut m = serde_json::Map::new();
            if let Some(obj) = raw_args.as_object() {
                for (k, v) in obj {
                    if !matches!(k.as_str(), "action" | "args" | "__tool_use_purpose" | "toolSummary") {
                        m.insert(k.clone(), v.clone());
                    }
                }
            }
            m
        }
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            let schema_str = browser_action_schema(canonical)
                .and_then(|t| serde_json::to_string(&t["inputSchema"]).ok())
                .unwrap_or_default();
            return Err(tool_error(&format!(
                "`args` for `{CALL_TOOL}` must be a JSON object.\nExpected `args` schema for `{canonical}`: {schema_str}"
            )));
        }
    };
    inner.remove("__tool_use_purpose");
    inner.remove("toolSummary");
    Ok((canonical, Value::Object(inner)))
}

fn runtime_ctx(hub: &crate::hub::Hub, sid: &str) -> crate::guides::BrowserRuntimeCtx {
    let plan_mode = hub
        .info(sid)
        .is_ok_and(|info| info.permission_mode.as_deref() == Some("plan"));
    let settings = hub.settings.read().unwrap().clone();
    crate::guides::BrowserRuntimeCtx {
        plan_mode,
        denied_actions: settings.browser.denied_actions,
        allowed_domains: settings.browser.allowed_domains,
        persistent_profile: settings.browser.persistent_profile,
    }
}
/// A headless browser nobody used for this long is closed; the next call starts a new one
const IDLE: Duration = Duration::from_secs(3600);
/// One tool call, including a page load and the longest wait
const CALL_TIMEOUT: Duration = Duration::from_secs(150);
fn err_browser_missing() -> AppError {
    AppError::coded(
        error_codes::NOT_FOUND,
        "browser.notFound",
        "No Chrome, Edge, or Chromium found on this host; install Chrome or set the browser path in host settings",
    )
}

fn err_profile_busy() -> AppError {
    AppError::busy(
        "browser.profileBusy",
        "The persistent browser profile is already in use by another session; turn off the AI browser in that session or disable 'Keep logins' in host settings",
    )
}

fn err_invalid_sid() -> AppError {
    AppError::coded(error_codes::INVALID_PARAMS, "session.invalidId", "Invalid session ID")
}

fn err_invalid_profile_id() -> AppError {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "browser.invalidProfileId",
        "Invalid browser container ID",
    )
}
/// Waiting this long for a viewer's ack, then the next frame goes anyway (a lost ack must not freeze the view)
const ACK_TIMEOUT: Duration = Duration::from_secs(2);
const IMAGE_PREFIX: &str = "browser-";

/// A screencast frame numbered per slot, so `seq` never goes back when the browser restarts
pub struct ViewFrame {
    pub seq: u64,
    pub frame: Arc<yi_browser::Frame>,
}

/// The browser of one session, kept outside the grant lock so slow launches and calls don't block the gateway
struct Slot {
    /// Fixed when the grant is made, so closing deletes the directory the browser actually used
    profile: PathBuf,
    /// The shared or container profile that keeps logins: never deleted on stop/idle
    persistent: bool,
    /// Persistent container profile id when owned by a `ToolKind::Browser` session
    profile_id: Option<String>,
    /// Serializes Chrome start/close and on-disk clear_data per container profile id
    profile_lock: Option<Arc<AsyncMutex<()>>>,
    /// Owner session id for shared Ask AI side-chat grants
    owner_sid: Option<String>,
    downloads: PathBuf,
    browser: AsyncMutex<Option<Arc<Browser>>>,
    /// The running browser, readable without waiting for a launch
    live: Mutex<Option<Arc<Browser>>>,
    last_used: Mutex<Option<Instant>>,
    /// A browser was started before in this grant: a new one means refs and tabs are gone
    started: AtomicBool,
    /// Headless (the default) or a real window (6.2)
    headless: AtomicBool,
    /// Told to the AI with its next result
    note: Mutex<Option<String>>,
    frames: watch::Sender<Option<Arc<ViewFrame>>>,
    /// Bumped when anything in the live view's status may have changed
    ticks: watch::Sender<u64>,
    seq: AtomicU64,
    viewers: Mutex<HashMap<u64, CastConfig>>,
    closed: AtomicBool,
}

impl Slot {
    fn with_meta(
        profile: PathBuf,
        persistent: bool,
        profile_id: Option<String>,
        profile_lock: Option<Arc<AsyncMutex<()>>>,
        owner_sid: Option<String>,
        downloads: PathBuf,
    ) -> Self {
        Slot {
            profile,
            persistent,
            profile_id,
            profile_lock,
            owner_sid,
            downloads,
            browser: AsyncMutex::new(None),
            live: Mutex::new(None),
            last_used: Mutex::new(None),
            started: AtomicBool::new(false),
            headless: AtomicBool::new(true),
            note: Mutex::new(None),
            frames: watch::channel(None).0,
            ticks: watch::channel(0).0,
            seq: AtomicU64::new(0),
            viewers: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        }
    }

    fn tick(&self) {
        self.ticks.send_modify(|v| *v += 1);
    }

    fn live(&self) -> Option<Arc<Browser>> {
        self.live.lock().unwrap().as_ref().filter(|b| b.alive()).cloned()
    }

    /// The largest size and quality any viewer asked for; one screencast serves them all
    fn cast(&self) -> Option<CastConfig> {
        let v = self.viewers.lock().unwrap();
        let w = v.values().map(|c| c.max_width).max()?;
        let q = v.values().map(|c| c.quality).max()?;
        Some(CastConfig { max_width: w, max_height: w, quality: q })
    }

    fn apply_cast(&self) {
        if let Some(b) = self.live() {
            b.set_screencast(self.cast());
        }
    }
}

struct Grant {
    ticket: String,
    paused: bool,
    proxy: Option<(u32, Option<u32>)>,
    /// Boundary nonce, random per grant
    nonce: String,
    slot: Arc<Slot>,
    /// True when this grant is an AI Copilot side chat borrowing a parent Browser session's live Slot
    shared: bool,
}

pub struct Browsers {
    grants: Mutex<HashMap<String, Grant>>,
    profile_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// Per-session counter bumped on pause/stop, aborting that session's in-flight call
    cancel: watch::Sender<HashMap<String, u64>>,
}

impl Browsers {
    fn profile_lock(&self, profile_id: &str) -> Arc<AsyncMutex<()>> {
        self.profile_locks
            .lock()
            .unwrap()
            .entry(profile_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }
}

impl Default for Browsers {
    fn default() -> Self {
        Self::new()
    }
}

fn ticket_path(sid: &str) -> PathBuf {
    crate::paths::base_dir().join("browser").join("tickets").join(format!("{sid}.json"))
}

fn profile_dir(sid: &str) -> PathBuf {
    crate::paths::base_dir().join("browser").join("profiles").join(sid)
}

fn persistent_dir() -> PathBuf {
    crate::paths::base_dir().join("browser").join("profiles").join("persistent")
}

pub fn is_safe_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn container_dir(profile_id: &str) -> PathBuf {
    crate::paths::base_dir().join("browser").join("containers").join(profile_id)
}

pub fn dir_size_bytes(path: &std::path::Path) -> u64 {
    dir_size_bytes_depth(path, 0)
}

fn dir_size_bytes_depth(path: &std::path::Path, depth: usize) -> u64 {
    if depth >= MAX_PROFILE_COPY_DEPTH {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(path) else { return 0 };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let ep = entry.path();
        if is_browser_reparse_or_symlink(&ep, &ft) {
            continue;
        }
        if ft.is_file() {
            total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
        } else if ft.is_dir() {
            total = total.saturating_add(dir_size_bytes_depth(&ep, depth + 1));
        }
    }
    total
}

fn should_skip_clone_entry(name: &str) -> bool {
    matches!(
        name,
        "Cache"
            | "Code Cache"
            | "GPUCache"
            | "GrShaderCache"
            | "GraphiteDawnCache"
            | "ShaderCache"
            | "Crashpad"
            | "CacheStorage"
            | "DevToolsActivePort"
            | "lockfile"
            | "LOCK"
    ) || name.starts_with("Singleton")
}

const MAX_PROFILE_COPY_DEPTH: usize = 32;

fn is_browser_reparse_or_symlink(path: &std::path::Path, ft: &std::fs::FileType) -> bool {
    if ft.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if let Ok(md) = std::fs::symlink_metadata(path) {
            if (md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return true;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    false
}

fn copy_dir_filtered(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    copy_dir_filtered_depth(src, dst, 0)
}

fn copy_dir_filtered_depth(src: &std::path::Path, dst: &std::path::Path, depth: usize) -> Result<()> {
    if !src.exists() || depth > MAX_PROFILE_COPY_DEPTH {
        return Ok(());
    }
    if let (Ok(cs), Ok(cd)) = (std::fs::canonicalize(src), std::fs::canonicalize(dst)) {
        if cs == cd || cd.starts_with(&cs) || cs.starts_with(&cd) {
            return Ok(());
        }
    }
    std::fs::create_dir_all(dst)?;
    let canon_dst = std::fs::canonicalize(dst).ok();
    for entry in std::fs::read_dir(src)? {
        let Ok(entry) = entry else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        let s = entry.path();
        if is_browser_reparse_or_symlink(&s, &ft) {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_clone_entry(&name_str) {
            continue;
        }
        if let Some(ref cd) = canon_dst {
            if std::fs::canonicalize(&s).ok().as_ref() == Some(cd) {
                continue;
            }
        }
        let d = dst.join(&name);
        if ft.is_dir() {
            let _ = copy_dir_filtered_depth(&s, &d, depth + 1);
        } else if ft.is_file() {
            // Best-effort copy: ignore transient/locked browser lock files if source Chrome is running
            let _ = std::fs::copy(&s, &d);
        }
    }
    Ok(())
}

pub fn clone_container_dir(src_id: &str, dst_id: &str) -> Result<()> {
    if !is_safe_profile_id(src_id) || !is_safe_profile_id(dst_id) {
        return Err(err_invalid_profile_id().into());
    }
    let src = container_dir(src_id);
    if !src.exists() {
        return Ok(());
    }
    copy_dir_filtered(&src, &container_dir(dst_id))
}

pub fn remove_container_dir(profile_id: &str) {
    if !is_safe_profile_id(profile_id) {
        return;
    }
    let dir = container_dir(profile_id);
    for _ in 0..10 {
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    remove_container_downloads_dir(profile_id);
}

fn remove_dir_retry(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn remove_file_retry(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn clear_disk_cache(profile: &std::path::Path) -> Result<()> {
    for rel in [
        "Default/Cache",
        "Default/Code Cache",
        "Default/GPUCache",
        "Default/Service Worker/CacheStorage",
        "GrShaderCache",
        "GraphiteDawnCache",
        "ShaderCache",
    ] {
        remove_dir_retry(&profile.join(rel))?;
    }
    Ok(())
}

const COOKIE_SEED_FILE: &str = ".yi-cookie-seed.json";

fn write_cookie_seed(profile_dir: &std::path::Path, cookies: &[BrowserCookie]) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(profile_dir)?;
    let bytes = serde_json::to_vec(cookies)?;
    let path = profile_dir.join(COOKIE_SEED_FILE);
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?
    };
    #[cfg(not(unix))]
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)?;
    f.write_all(&bytes)?;
    Ok(())
}

fn clear_disk_cookies(profile: &std::path::Path) -> Result<()> {
    for rel in [
        "Default/Network/Cookies",
        "Default/Network/Cookies-journal",
        "Default/Cookies",
        "Default/Cookies-journal",
        COOKIE_SEED_FILE,
    ] {
        remove_file_retry(&profile.join(rel))?;
    }
    Ok(())
}

fn downloads_dir(sid: &str) -> PathBuf {
    crate::paths::base_dir().join("browser").join("downloads").join(sid)
}

pub fn container_downloads_dir(profile_id: &str) -> PathBuf {
    crate::paths::base_dir()
        .join("browser")
        .join("downloads")
        .join("profiles")
        .join(profile_id)
}

pub fn remove_container_downloads_dir(profile_id: &str) {
    if !is_safe_profile_id(profile_id) {
        return;
    }
    let dir = container_downloads_dir(profile_id);
    for _ in 0..8 {
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

pub fn remove_downloads_dir(sid: &str) {
    if !crate::hub::is_safe_ticket_sid(sid) {
        return;
    }
    let dir = downloads_dir(sid);
    for _ in 0..8 {
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn is_safe_download_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.contains(['/', '\\', '\0'])
}

fn meta_mtime_ms(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Settings that change how a browser is launched: a change closes running browsers so the next call uses them
fn launch_policy(b: &BrowserSettings) -> (Option<&str>, Vec<String>, bool, bool) {
    (b.executable_path.as_deref(), clean_domains(&b.allowed_domains), b.ignore_https_errors, b.hi_dpi)
}

fn clean_domains(list: &[String]) -> Vec<String> {
    list.iter().map(|d| d.trim().trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_ascii_lowercase()).filter(|d| !d.is_empty()).collect()
}

/// The browser this host would use
pub fn find(settings: &DaemonSettings) -> Option<PathBuf> {
    let explicit = settings.browser.executable_path.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(crate::paths::expand);
    yi_browser::find_browser(explicit.as_deref())
}

impl Browsers {
    pub fn new() -> Self {
        let (cancel, _) = watch::channel(HashMap::new());
        Self {
            grants: Mutex::new(HashMap::new()),
            profile_locks: Mutex::new(HashMap::new()),
            cancel,
        }
    }

    pub fn status(&self, sid: Option<&str>, settings: &DaemonSettings) -> Value {
        let path = find(settings);
        let grants = self.grants.lock().unwrap();
        let grant = sid.and_then(|s| grants.get(s));
        let running = grant.and_then(|g| g.slot.live());
        let b = &settings.browser;
        json!({
            "status": if path.is_none() { "browserMissing" }
                else if grant.is_some_and(|g| g.paused) { "paused" }
                else if grant.is_some() { "ready" } else { "disabled" },
            "enabled": grant.is_some(),
            "paused": grant.is_some_and(|g| g.paused),
            "browserPath": path.map(|p| p.to_string_lossy().into_owned()),
            "running": running.is_some(),
            "version": running.as_ref().map(|b| b.version.clone()),
            "tabs": running.as_ref().map(|b| b.tab_list().into_iter().map(|(id, url, title, current)| json!({"id": id, "url": url, "title": title, "current": current})).collect::<Vec<_>>()),
            "dialog": running.as_ref().and_then(|b| b.pending_dialog()).map(|d| json!({"kind": d.kind, "message": d.message})),
            "headless": grant.is_none_or(|g| g.slot.headless.load(Ordering::SeqCst)),
            "persistent": grant.is_some_and(|g| g.slot.persistent),
            "viewers": grant.map(|g| g.slot.viewers.lock().unwrap().len()).unwrap_or(0),
            "allowedDomains": clean_domains(&b.allowed_domains),
            "deniedActions": b.denied_actions,
            "persistentProfile": b.persistent_profile,
            "ignoreHttpsErrors": b.ignore_https_errors,
            "hiDpi": b.hi_dpi,
            "hasDisplay": yi_browser::has_display(),
            "runningBrowsers": grants.values().filter(|g| g.slot.live().is_some()).count(),
        })
    }

    /// Turn the browser on for a session: a fresh ticket and an empty profile. The browser itself starts on first use
    pub fn configure(&self, sid: &str, settings: &DaemonSettings) -> Result<()> {
        if !crate::hub::is_safe_ticket_sid(sid) {
            return Err(err_invalid_sid().into());
        }
        if find(settings).is_none() {
            return Err(err_browser_missing().into());
        }
        let path = ticket_path(sid);
        let ticket = uuid::Uuid::new_v4().to_string();
        write_ticket_file(&path, &ticket)?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        // Logins survive only without an allowlist: pages saved in the profile could run before the guard is in
        let persistent = settings.browser.persistent_profile && clean_domains(&settings.browser.allowed_domains).is_empty();
        let mut grants = self.grants.lock().unwrap();
        if persistent && grants.iter().any(|(k, g)| k != sid && g.slot.persistent && g.slot.profile_id.is_none()) {
            return Err(err_profile_busy().into());
        }
        let slot = Arc::new(Slot::with_meta(
            if persistent { persistent_dir() } else { profile_dir(sid) },
            persistent,
            None,
            None,
            Some(sid.to_string()),
            downloads_dir(sid),
        ));
        let old = grants.insert(sid.to_string(), Grant { ticket, paused: false, proxy: None, nonce, slot: slot.clone(), shared: false });
        drop(grants);
        self.bump(sid);
        match old {
            // The old browser goes first; the new one starts on first use with an empty profile
            Some(g) => close_slot(g.slot, false),
            None if !persistent => {
                let _ = std::fs::remove_dir_all(&slot.profile);
            }
            None => {}
        }
        Ok(())
    }

    /// Configure a persistent container-backed slot owned by a `ToolKind::Browser` session (idempotent for same profile).
    pub fn configure_container(&self, sid: &str, profile_id: &str, settings: &DaemonSettings) -> Result<()> {
        if !crate::hub::is_safe_ticket_sid(sid) {
            return Err(err_invalid_sid().into());
        }
        if !is_safe_profile_id(profile_id) {
            return Err(err_invalid_profile_id().into());
        }
        if find(settings).is_none() {
            return Err(err_browser_missing().into());
        }
        let mut grants = self.grants.lock().unwrap();
        if grants.iter().any(|(k, g)| k != sid && !g.shared && g.slot.profile_id.as_deref() == Some(profile_id)) {
            return Err(AppError::busy(
                "browser.containerInUse",
                "This container is already in use by another Chrome (CDP) browser session; close or switch that session first",
            )
            .into());
        }
        if let Some(cur) = grants.get(sid) {
            if !cur.shared && cur.slot.profile_id.as_deref() == Some(profile_id) && !cur.slot.closed.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
        let path = ticket_path(sid);
        let ticket = uuid::Uuid::new_v4().to_string();
        write_ticket_file(&path, &ticket)?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let plock = self.profile_lock(profile_id);
        let slot = Arc::new(Slot::with_meta(
            container_dir(profile_id),
            true,
            Some(profile_id.to_string()),
            Some(plock),
            Some(sid.to_string()),
            container_downloads_dir(profile_id),
        ));
        let old = grants.insert(
            sid.to_string(),
            Grant { ticket, paused: false, proxy: None, nonce, slot, shared: false },
        );
        drop(grants);
        self.bump(sid);
        if let Some(g) = old {
            if !g.shared {
                close_slot(g.slot, false);
            }
        }
        Ok(())
    }

    /// Share an existing container browser Slot with a child Ask AI side chat (`shared = true`).
    /// Idempotent when `side_sid` is already bound to the same live owner slot (preserves ticket & pause state).
    pub fn configure_shared(&self, side_sid: &str, parent_sid: &str, settings: &DaemonSettings) -> Result<()> {
        if !crate::hub::is_safe_ticket_sid(side_sid) {
            return Err(err_invalid_sid().into());
        }
        if find(settings).is_none() {
            return Err(err_browser_missing().into());
        }
        let path = ticket_path(side_sid);
        let parent_slot = {
            let grants = self.grants.lock().unwrap();
            let ps = grants
                .get(parent_sid)
                .filter(|g| !g.slot.closed.load(Ordering::SeqCst))
                .map(|g| g.slot.clone())
                .ok_or_else(|| {
                    AppError::i18n(
                        "browser.containerNotStarted",
                        "Browser container has not started yet",
                    )
                })?;
            if let Some(cur) = grants.get(side_sid) {
                if cur.shared && Arc::ptr_eq(&cur.slot, &ps) && path.is_file() {
                    return Ok(());
                }
            }
            ps
        };
        let ticket = uuid::Uuid::new_v4().to_string();
        write_ticket_file(&path, &ticket)?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let old = {
            let mut grants = self.grants.lock().unwrap();
            grants.insert(
                side_sid.to_string(),
                Grant { ticket, paused: false, proxy: None, nonce, slot: parent_slot, shared: true },
            )
        };
        self.bump(side_sid);
        if let Some(g) = old {
            if !g.shared {
                close_slot(g.slot, false);
            }
        }
        Ok(())
    }

    /// Close a `ToolKind::Browser` container slot cleanly (waiting for Chrome to flush cookies to disk), without deleting the container dir.
    pub async fn close_container_slot(&self, sid: &str) {
        let (slot, shared_sids) = {
            let mut grants = self.grants.lock().unwrap();
            let shared_sids: Vec<String> = grants
                .iter()
                .filter_map(|(k, g)| (g.shared && g.slot.owner_sid.as_deref() == Some(sid)).then(|| k.clone()))
                .collect();
            for s in &shared_sids {
                grants.remove(s);
                if crate::hub::is_safe_ticket_sid(s) {
                    let _ = std::fs::remove_file(ticket_path(s));
                }
            }
            let own = grants.remove(sid);
            if crate::hub::is_safe_ticket_sid(sid) {
                let _ = std::fs::remove_file(ticket_path(sid));
            }
            (own.filter(|g| !g.shared).map(|g| g.slot), shared_sids)
        };
        self.bump(sid);
        for s in shared_sids {
            self.bump(&s);
        }
        if let Some(slot) = slot {
            slot.closed.store(true, Ordering::SeqCst);
            let _pguard = match slot.profile_lock.as_ref() {
                Some(l) => Some(l.lock().await),
                None => None,
            };
            let b = slot.browser.lock().await.take();
            slot.live.lock().unwrap().take();
            if let Some(b) = b {
                b.close().await;
            }
            slot.tick();
        }
    }

    pub async fn close_profile_slots(&self, profile_id: &str) {
        let owners: Vec<String> = self
            .grants
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(k, g)| (!g.shared && g.slot.profile_id.as_deref() == Some(profile_id)).then(|| k.clone()))
            .collect();
        for sid in owners {
            self.close_container_slot(&sid).await;
        }
    }

    /// Snapshot live cookies from a running source Chrome CDP container into the cloned destination seed file.
    pub async fn snapshot_live_cookies_to_clone(&self, src_profile_id: &str, dst_profile_id: &str) {
        if !is_safe_profile_id(src_profile_id) || !is_safe_profile_id(dst_profile_id) {
            return;
        }
        let browser = {
            let grants = self.grants.lock().unwrap();
            grants
                .values()
                .find(|g| !g.shared && g.slot.profile_id.as_deref() == Some(src_profile_id))
                .and_then(|g| g.slot.live.lock().unwrap().clone())
        };
        let Some(browser) = browser else { return };
        if let Ok(list) = browser.cookies_list_raw(None, true).await {
            let proto_list: Vec<BrowserCookie> = list.into_iter().map(proto_cookie).collect();
            if !proto_list.is_empty() {
                let _ = write_cookie_seed(&container_dir(dst_profile_id), &proto_list);
            }
        }
    }

    pub fn release_proxy(&self, sid: &str) {
        if let Some(g) = self.grants.lock().unwrap().get_mut(sid) {
            g.proxy = None;
        }
    }

    /// stop / pause / resume. Stopping closes the browser and deletes its profile (unless `persistent` or `shared`)
    pub fn change(&self, sid: &str, action: &str) -> Result<()> {
        let mut grants = self.grants.lock().unwrap();
        match action {
            "stop" | "disable" => {
                let Some(g) = grants.remove(sid) else { return Ok(()) };
                if crate::hub::is_safe_ticket_sid(sid) {
                    let _ = std::fs::remove_file(ticket_path(sid));
                }
                if g.shared {
                    drop(grants);
                    self.bump(sid);
                    return Ok(());
                }
                let shared_sids: Vec<String> = grants
                    .iter()
                    .filter_map(|(k, sg)| (sg.shared && sg.slot.owner_sid.as_deref() == Some(sid)).then(|| k.clone()))
                    .collect();
                for s in &shared_sids {
                    grants.remove(s);
                    if crate::hub::is_safe_ticket_sid(s) {
                        let _ = std::fs::remove_file(ticket_path(s));
                    }
                }
                drop(grants);
                self.bump(sid);
                for s in shared_sids {
                    self.bump(&s);
                }
                g.slot.closed.store(true, Ordering::SeqCst);
                g.slot.tick();
                close_slot(g.slot, true);
            }
            "pause" | "resume" => {
                let paused = action == "pause";
                let slot = {
                    let g = grants.get_mut(sid).ok_or_else(|| {
                        AppError::i18n(
                            "browser.notEnabled",
                            "AI browser is not enabled for this session",
                        )
                    })?;
                    g.paused = paused;
                    (g.shared, g.slot.clone())
                };
                let mut bumped = vec![sid.to_string()];
                if !slot.0 {
                    for (k, sg) in grants.iter_mut() {
                        if sg.shared && sg.slot.owner_sid.as_deref() == Some(sid) {
                            sg.paused = paused;
                            bumped.push(k.clone());
                        }
                    }
                }
                drop(grants);
                for k in bumped {
                    self.bump(&k);
                }
                slot.1.tick();
            }
            _ => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "browser.unknownAction",
                    "Unknown browser control action",
                )
                .into());
            }
        }
        Ok(())
    }

    fn bump(&self, sid: &str) {
        self.cancel.send_modify(|m| *m.entry(sid.to_string()).or_default() += 1);
    }

    pub fn enabled(&self, sid: &str) -> bool {
        self.grants.lock().unwrap().contains_key(sid)
    }

    pub fn resume_if_paused(&self, sid: &str) {
        let paused = self.grants.lock().unwrap().get(sid).is_some_and(|g| g.paused);
        if paused {
            let _ = self.change(sid, "resume");
        }
    }

    /// Turning the browser on is the user's authorization; Claude need not ask for every click. Plan mode is still
    /// enforced by the gateway
    pub fn authorizes(&self, sid: &str, name: &str) -> bool {
        let Some(tool) = name.strip_prefix("mcp__yi_browser__") else { return false };
        is_known_tool(tool) && self.grants.lock().unwrap().get(sid).is_some_and(|g| !g.paused)
    }

    pub fn mcp_config(&self, sid: &str) -> Option<Value> {
        self.grants.lock().unwrap().get(sid)?;
        Some(json!({"command": std::env::current_exe().ok()?.to_string_lossy(), "args": proxy_args(std::env::var_os("YI_CONSOLE_HOME"), sid, &ticket_path(sid))}))
    }

    fn check(&self, sid: &str, ticket: &str, active: bool) -> Result<(Arc<Slot>, String, bool)> {
        let grants = self.grants.lock().unwrap();
        let g = grants.get(sid).ok_or_else(|| {
            AppError::forbidden(
                "browser.disabled",
                "AI browser is turned off; ask the user to enable it again",
            )
        })?;
        if g.ticket != ticket {
            return Err(AppError::unauthorized(
                "browser.ticketInvalid",
                "Browser connection is no longer valid; reconnect the session",
            )
            .into());
        }
        if active && g.paused {
            return Err(AppError::forbidden(
                "browser.paused",
                "Browser actions are paused and will resume on the user's next message",
            )
            .into());
        }
        Ok((g.slot.clone(), g.nonce.clone(), g.shared))
    }

    pub async fn proxy_call(&self, hub: &crate::hub::Hub, sid: &str, ticket: &str, packet: Value, pid: Option<u32>) -> Result<Value> {
        self.check(sid, ticket, false)?;
        let pid = pid.ok_or_else(|| {
            AppError::unauthorized(
                "browser.proxyPidUnknown",
                "Unable to verify browser proxy process",
            )
        })?;
        {
            let mut grants = self.grants.lock().unwrap();
            let g = grants.get_mut(sid).ok_or_else(|| {
                AppError::forbidden(
                    "browser.disabled",
                    "AI browser is turned off; ask the user to enable it again",
                )
            })?;
            let parent = process::parent(pid);
            match proxy_access(g.proxy, pid, parent, process::alive) {
                ProxyAccess::Deny => {
                    return Err(AppError::forbidden(
                        "browser.proxyDenied",
                        "yi_browser only accepts the proxy started by the AI tool itself; call yi_browser tools directly",
                    )
                    .into());
                }
                ProxyAccess::Bind => g.proxy = Some((pid, parent)),
                ProxyAccess::Allow => {}
            }
        }
        self.mcp(hub, sid, ticket, packet).await
    }

    pub async fn mcp(&self, hub: &crate::hub::Hub, sid: &str, ticket: &str, packet: Value) -> Result<Value> {
        self.check(sid, ticket, false)?;
        let params = &packet["params"];
        match packet["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "serverInfo": {"name": SERVER, "version": yi_proto::DAEMON_VERSION},
                "capabilities": {"tools": {}, "resources": {}},
                "instructions": crate::guides::BROWSER_STUB,
            })),
            "tools/list" => Ok(json!({"tools": crate::guides::browser_tool_schemas()})),
            "ping" => Ok(json!({})),
            "resources/list" => Ok(json!({"resources": crate::guides::browser_resource_list()})),
            "resources/read" => {
                let uri = params["uri"].as_str().unwrap_or("");
                let topic = if uri == "yi://browser/guide" {
                    "overview"
                } else if let Some(rest) = uri.strip_prefix("yi://browser/guide/") {
                    rest
                } else {
                    bail!("Unknown browser resource: {uri}");
                };
                let ctx = runtime_ctx(hub, sid);
                let (_canonical, text) = crate::guides::render_browser_guide(Some(topic), Some(&ctx))?;
                Ok(json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/markdown",
                        "text": text,
                    }]
                }))
            }
            "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
            "prompts/list" => Ok(json!({"prompts": []})),
            "tools/call" => self.tool_call(hub, sid, ticket, params).await,
            m => bail!("Unsupported yi_browser MCP request: {m}"),
        }
    }

    fn upload_roots_for_grant(
        shared: bool,
        info_cwd: &str,
        sid: &str,
        downloads: &std::path::Path,
    ) -> yi_browser::UploadRoots {
        if shared {
            // Ask AI side chats share a live browser container and must never default to reading/uploading the user's home tree.
            yi_browser::UploadRoots {
                cwd: Some(downloads.to_path_buf()),
                roots: vec![
                    downloads.to_path_buf(),
                    crate::paths::base_dir().join("uploads").join(sid),
                ],
            }
        } else {
            yi_browser::UploadRoots {
                cwd: Some(crate::paths::expand(info_cwd)),
                roots: vec![crate::paths::expand(info_cwd), downloads.to_path_buf()],
            }
        }
    }

    fn handle_guide(&self, hub: &crate::hub::Hub, sid: &str, ticket: &str, raw_args: &Value) -> Result<Value> {
        self.check(sid, ticket, false)?;
        let mut args = raw_args.as_object().cloned().unwrap_or_default();
        args.remove("__tool_use_purpose");
        args.remove("toolSummary");
        let ctx = runtime_ctx(hub, sid);
        if let Some(req_action) = args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if matches!(req_action, "all" | "list") {
                let text = format!(
                    "yi_browser actions · yi-agentd {} · mode={}\n\n{}",
                    yi_proto::DAEMON_VERSION,
                    if ctx.plan_mode { "plan" } else { "normal" },
                    crate::guides::render_browser_actions_directory()
                );
                let actions: Vec<Value> = yi_browser::tools()
                    .into_iter()
                    .map(|t| {
                        let name = t["name"].as_str().unwrap_or("").to_string();
                        let desc = t["description"].as_str().unwrap_or("").to_string();
                        json!({
                            "name": name,
                            "summary": desc.split(". ").next().unwrap_or(&desc),
                        })
                    })
                    .collect();
                return Ok(tool_ok(
                    &text,
                    json!({
                        "server": SERVER,
                        "action": req_action,
                        "version": yi_proto::DAEMON_VERSION,
                        "planMode": ctx.plan_mode,
                        "deniedActions": ctx.denied_actions,
                        "allowedDomains": ctx.allowed_domains,
                        "actions": actions,
                    }),
                ));
            }
            let Some(canonical) = normalize_browser_action(req_action) else {
                return Ok(tool_error(&format!(
                    "Unknown browser action `{req_action}`. Available actions: {}. Call `{GUIDE_TOOL}()` for summaries.",
                    available_browser_actions_list()
                )));
            };
            let tool = browser_action_schema(canonical)
                .ok_or_else(|| anyhow!("Missing schema for browser action `{canonical}`"))?;
            let desc = tool["description"].as_str().unwrap_or("");
            let schema = tool["inputSchema"].clone();
            let text = format!(
                "Action `{canonical}`\n{desc}\n\nargs inputSchema:\n{}\n\nInvoke with `{CALL_TOOL}`: {{\"action\":\"{canonical}\",\"args\":{{...}}}}",
                serde_json::to_string_pretty(&schema).unwrap_or_default()
            );
            return Ok(tool_ok(
                &text,
                json!({
                    "server": SERVER,
                    "action": canonical,
                    "version": yi_proto::DAEMON_VERSION,
                    "planMode": ctx.plan_mode,
                    "deniedActions": ctx.denied_actions,
                    "allowedDomains": ctx.allowed_domains,
                    "inputSchema": schema,
                }),
            ));
        }
        let topic_arg = args.get("topic").and_then(Value::as_str);
        let (topic, text) = match crate::guides::render_browser_guide(topic_arg, Some(&ctx)) {
            Ok(v) => v,
            Err(e) => return Ok(tool_error(&e.to_string())),
        };
        Ok(tool_ok(
            &text,
            json!({
                "server": SERVER,
                "topic": topic,
                "version": yi_proto::DAEMON_VERSION,
                "planMode": ctx.plan_mode,
                "deniedActions": ctx.denied_actions,
                "allowedDomains": ctx.allowed_domains,
            }),
        ))
    }

    async fn tool_call(&self, hub: &crate::hub::Hub, sid: &str, ticket: &str, params: &Value) -> Result<Value> {
        let name = params["name"].as_str().ok_or_else(|| anyhow!("Missing tool name"))?;
        if name == GUIDE_TOOL {
            return self.handle_guide(hub, sid, ticket, &params["arguments"]);
        }
        let (tool, args) = if name == CALL_TOOL {
            match parse_browser_call(&params["arguments"]) {
                Ok((canonical, inner)) => (canonical.to_string(), inner),
                Err(err_resp) => return Ok(err_resp),
            }
        } else if yi_browser::tool_names().any(|t| t == name) {
            // Backward compatibility for legacy direct browser_* calls (e.g. resumed sessions)
            let mut map = params["arguments"].as_object().cloned().unwrap_or_default();
            // Kiro's display-only field
            map.remove("__tool_use_purpose");
            map.remove("toolSummary");
            (name.to_string(), Value::Object(map))
        } else {
            bail!("Unknown browser tool: {name}");
        };
        if serde_json::to_vec(&args)?.len() > 256 * 1024 {
            bail!("Browser tool arguments are too large");
        }
        let info = hub.info(sid)?;
        let category = yi_browser::category(&tool, &args).unwrap_or("interact");
        if info.permission_mode.as_deref() == Some("plan") && !yi_browser::READ_ONLY.contains(&category) {
            return Ok(tool_error("Read-only plan mode: only opening, browsing, and reading pages are allowed; clicking, typing, and handling dialogs are disabled"));
        }
        let settings = hub.settings.read().unwrap().clone();
        if settings.browser.denied_actions.iter().any(|d| d.trim() == category) {
            return Ok(tool_error(&format!("Host settings deny browser actions in category '{category}'")));
        }
        let (slot, nonce, shared) = self.check(sid, ticket, true)?;
        let uploads = Self::upload_roots_for_grant(shared, &info.cwd, sid, &slot.downloads);
        let label = label(&tool, &args);
        let id = uuid::Uuid::new_v4().to_string();
        let event = |status: &str, ms: u64, url: String, images: Vec<ImageRef>| EventBody::BrowserUse {
            action_id: id.clone(),
            tool: tool.clone(),
            status: status.into(),
            message: label.clone(),
            duration_ms: ms,
            url,
            images,
        };
        hub.desktop_event(sid, event("running", 0, String::new(), vec![]));
        let start = Instant::now();
        let mut cancel = self.cancel.subscribe();
        let before = cancel.borrow().get(sid).copied();
        let run = async {
            let (browser, restarted) = ensure(&slot, &settings).await?;
            let mut out = browser.call_with(&tool, &args, &uploads).await?;
            if let Some(n) = slot.note.lock().unwrap().take() {
                out.notes.insert(0, n);
            } else if restarted {
                out.notes.insert(0, "The browser was restarted: previous tabs and refs are no longer valid".into());
            }
            Ok::<_, anyhow::Error>(out)
        };
        let result = tokio::select! {
            biased;
            _ = cancel.wait_for(|m| m.get(sid).copied() != before) => Err(anyhow!("Browser action was interrupted by the user; the outcome is unknown—run browser_snapshot to inspect the page first")),
            r = tokio::time::timeout(CALL_TIMEOUT, run) => r.unwrap_or_else(|_| Err(anyhow!("Browser action timed out; run browser_snapshot to inspect the page before continuing"))),
        };
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        // Nothing reported as done after the user stopped it
        let result = result.and_then(|r| self.check(sid, ticket, false).map(|_| r));
        let ms = start.elapsed().as_millis() as u64;
        match result {
            Ok(out) => {
                let mime = if out.image_mime.is_empty() { "image/png" } else { out.image_mime };
                let images = match &out.image {
                    Some(png) => save_image(sid, png, mime).map(|i| vec![i]).unwrap_or_default(),
                    None => vec![],
                };
                hub.desktop_event(sid, event("completed", ms, out.url.clone(), images.clone()));
                let mut content = vec![json!({"type": "text", "text": out.text(&nonce)})];
                if let Some(png) = &out.image {
                    if info.tool == ToolKind::Kiro {
                        // Kiro CLI v2 shows MCP images to the model as base64 text; its own file reader works
                        for image in &images {
                            let path = crate::paths::base_dir().join("uploads").join(sid).join(&image.id);
                            content.push(json!({"type": "text", "text": format!("Screenshot saved to {}. Kiro CLI cannot view MCP image blocks: open this exact file with your built-in image reading tool before judging pixels.", path.display())}));
                        }
                    } else {
                        content.push(json!({"type": "image", "mimeType": mime, "data": base64::engine::general_purpose::STANDARD.encode(png)}));
                    }
                }
                Ok(json!({"content": content}))
            }
            Err(e) => {
                let url = slot.live().map(|b| b.current_url()).unwrap_or_default();
                hub.desktop_event(sid, event("failed", ms, url, vec![]));
                Ok(tool_error(&format!("{e:#}")))
            }
        }
    }
}

impl Browsers {
    fn slot(&self, sid: &str) -> Result<Arc<Slot>> {
        self.grants
            .lock()
            .unwrap()
            .get(sid)
            .map(|g| g.slot.clone())
            .ok_or_else(|| {
                AppError::i18n(
                    "browser.notEnabled",
                    "AI browser is not enabled for this session",
                )
                .into()
            })
    }

    /// The person starts the browser before the AI does (to sign in, say)
    pub async fn start(&self, sid: &str, settings: &DaemonSettings) -> Result<()> {
        let slot = self.slot(sid)?;
        ensure(&slot, settings).await?;
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        Ok(())
    }

    /// Navigation from the live view's address bar and buttons: open (url) / back / forward / reload / tab (id) / new / close / syncTabs
    pub async fn navigate(&self, sid: &str, action: &str, p: &Value, settings: &DaemonSettings) -> Result<()> {
        let slot = self.slot(sid)?;
        let (b, _) = ensure(&slot, settings).await?;
        let has_shared = self
            .grants
            .lock()
            .unwrap()
            .values()
            .any(|g| g.shared && g.slot.owner_sid.as_deref() == Some(sid));
        match action {
            "syncTabs" => {
                let cur_tabs = b.tab_list();
                let is_fresh = cur_tabs.len() <= 1
                    && cur_tabs
                        .first()
                        .is_none_or(|t| t.1.is_empty() || t.1 == "about:blank");
                if is_fresh {
                    let tabs = p["tabs"].as_array().cloned().unwrap_or_default();
                    let active_id = p["activeTab"].as_str().unwrap_or("");
                    let mut opened_any = false;
                    let mut active_cdp_id = None;
                    for item in &tabs {
                        let url = item["url"].as_str().unwrap_or("").trim();
                        if !(url.starts_with("http://") || url.starts_with("https://")) {
                            continue;
                        }
                        let r = if !opened_any {
                            opened_any = true;
                            b.call("browser_open", &json!({"url": url})).await
                        } else {
                            b.call("browser_tabs", &json!({"action": "new", "url": url})).await
                        };
                        if r.is_ok() && item["id"].as_str() == Some(active_id) {
                            active_cdp_id = b.tab_list().into_iter().find(|t| t.3).map(|t| t.0);
                        }
                    }
                    if let Some(tid) = active_cdp_id {
                        let _ = b.call("browser_tabs", &json!({"action": "select", "tab": tid})).await;
                    }
                }
                *slot.last_used.lock().unwrap() = Some(Instant::now());
                slot.tick();
                return Ok(());
            }
            "new" => {
                let url = p["url"].as_str().unwrap_or("").trim();
                let args = if url.is_empty() {
                    json!({"action": "new"})
                } else {
                    json!({"action": "new", "url": url})
                };
                let r = b.call("browser_tabs", &args).await;
                *slot.last_used.lock().unwrap() = Some(Instant::now());
                r?;
                slot.tick();
                if has_shared {
                    *slot.note.lock().unwrap() = Some(format!(
                        "The user opened and switched to a new tab ({}); run browser_snapshot before continuing",
                        b.current_url()
                    ));
                }
                return Ok(());
            }
            "close" => {
                let tab = p["tab"].as_str().unwrap_or("");
                let r = b.call("browser_tabs", &json!({"action": "close", "tab": tab})).await;
                *slot.last_used.lock().unwrap() = Some(Instant::now());
                r?;
                slot.tick();
                return Ok(());
            }
            _ => {}
        }
        let (tool, args) = match action {
            "open" => ("browser_open", json!({"url": p["url"].as_str().unwrap_or("")})),
            "back" | "forward" | "reload" => ("browser_open", json!({"action": action})),
            "tab" | "select" => ("browser_tabs", json!({"action": "select", "tab": p["tab"].as_str().unwrap_or("")})),
            _ => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "browser.unknownAction",
                    "Unknown browser control action",
                )
                .into());
            }
        };
        // Through the tool lock: a person's navigation waits for the AI's current step instead of racing it
        let r = b.call(tool, &args).await;
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        r?;
        if slot.profile_id.is_none() || has_shared {
            *slot.note.lock().unwrap() = Some(format!(
                "The user navigated the AI browser to {}; the page and previous refs may have changed—run browser_snapshot before continuing",
                b.current_url()
            ));
        }
        slot.tick();
        Ok(())
    }

    /// Cookie inspection and mutation for a `ToolKind::Browser` CDP session.
    pub async fn session_cookies(&self, sid: &str, p: &Value, settings: &DaemonSettings) -> Result<Value> {
        let slot = self.slot(sid)?;
        let (b, _) = ensure(&slot, settings).await?;
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        let action = p["action"].as_str().unwrap_or("list");
        match action {
            "list" => {
                let all = p["all"].as_bool().unwrap_or(true);
                let url = p["url"].as_str();
                let list: Vec<BrowserCookie> = b
                    .cookies_list_raw(url, all)
                    .await?
                    .into_iter()
                    .map(proto_cookie)
                    .collect();
                Ok(json!({ "cookies": list }))
            }
            "set" => {
                let c: BrowserCookie = serde_json::from_value(p["cookie"].clone())?;
                b.cookie_set_raw(&raw_cookie(c), p["url"].as_str()).await?;
                Ok(json!({ "ok": true }))
            }
            "import" => {
                let list: Vec<BrowserCookie> = serde_json::from_value(p["cookies"].clone())?;
                let raw: Vec<RawCookie> = list.into_iter().map(raw_cookie).collect();
                let (imported, skipped) = b.cookies_import_raw(&raw).await?;
                Ok(json!({ "imported": imported, "skipped": skipped }))
            }
            "delete" => {
                let name = p["name"].as_str().unwrap_or("");
                let domain = p["domain"].as_str();
                let path = p["path"].as_str();
                let url = p["url"].as_str();
                let partition_key = p.get("partitionKey").filter(|v| !v.is_null());
                b.cookie_delete_raw(name, domain, path, url, partition_key).await?;
                Ok(json!({ "ok": true }))
            }
            "clear" => {
                b.clear_data_raw(true, false).await?;
                Ok(json!({ "ok": true }))
            }
            _ => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "browser.unknownCookieAction",
                    format!("Unknown cookie action: {action}"),
                )
                .param("action", action)
                .into());
            }
        }
    }

    /// Clear cookies and/or cache for a persistent container (serialized per container id across live and disk state).
    pub async fn session_clear_data(
        &self,
        _sid: &str,
        profile_id: &str,
        cookies: bool,
        cache: bool,
    ) -> Result<()> {
        if !is_safe_profile_id(profile_id) {
            return Err(err_invalid_profile_id().into());
        }
        let plock = self.profile_lock(profile_id);
        let _pguard = plock.lock().await;

        let owner_slot = {
            let grants = self.grants.lock().unwrap();
            grants
                .values()
                .find(|g| {
                    !g.shared
                        && !g.slot.closed.load(Ordering::SeqCst)
                        && g.slot.profile_id.as_deref() == Some(profile_id)
                })
                .map(|g| g.slot.clone())
        };
        if let Some(slot) = owner_slot {
            let live_browser = {
                let bguard = slot.browser.lock().await;
                bguard.as_ref().filter(|b| b.alive()).cloned()
            };
            if let Some(b) = live_browser {
                b.clear_data_raw(cookies, cache).await?;
                return Ok(());
            }
        }
        let dir = container_dir(profile_id);
        if dir.exists() {
            if cache {
                clear_disk_cache(&dir)?;
            }
            if cookies {
                clear_disk_cookies(&dir)?;
            }
        }
        Ok(())
    }

    /// List, delete, or clear per-container downloaded files on disk and in live CDP state.
    pub async fn session_downloads(&self, sid: &str, profile_id: Option<&str>, p: &Value) -> Result<Value> {
        if !crate::hub::is_safe_ticket_sid(sid) {
            return Err(err_invalid_sid().into());
        }
        let dir = match profile_id {
            Some(pid) => {
                if !is_safe_profile_id(pid) {
                    return Err(err_invalid_profile_id().into());
                }
                container_downloads_dir(pid)
            }
            None => downloads_dir(sid),
        };
        let live = {
            let grants = self.grants.lock().unwrap();
            grants
                .get(sid)
                .and_then(|g| g.slot.live())
                .or_else(|| {
                    profile_id.and_then(|pid| {
                        grants
                            .values()
                            .find(|g| !g.shared && !g.slot.closed.load(Ordering::SeqCst) && g.slot.profile_id.as_deref() == Some(pid))
                            .and_then(|g| g.slot.live())
                    })
                })
        };
        let action = p["action"].as_str().unwrap_or("list");
        match action {
            "list" => {
                let mut list: Vec<BrowserDownload> = Vec::new();
                let mut seen = std::collections::HashSet::<String>::new();
                if let Some(b) = live.as_ref() {
                    for d in b.view_state().downloads {
                        if d.state == "completed"
                            && !d.path.as_deref().is_some_and(|p| std::path::Path::new(p).is_file())
                        {
                            continue;
                        }
                        if let Some(fname) = d
                            .path
                            .as_deref()
                            .and_then(|p| std::path::Path::new(p).file_name())
                            .and_then(|n| n.to_str())
                        {
                            seen.insert(fname.to_ascii_lowercase());
                        }
                        if !d.name.is_empty() {
                            seen.insert(d.name.to_ascii_lowercase());
                        }
                        list.push(BrowserDownload {
                            id: d.guid,
                            name: d.name,
                            url: d.url,
                            state: d.state,
                            path: d.path,
                            received_bytes: d.received_bytes,
                            total_bytes: d.total_bytes,
                            updated_at: d.updated_at,
                        });
                    }
                }
                if dir.exists() {
                    if let Ok(entries) = std::fs::read_dir(&dir) {
                        for entry in entries.flatten() {
                            let Ok(ft) = entry.file_type() else { continue };
                            if !ft.is_file() {
                                continue;
                            }
                            let name = entry.file_name().to_string_lossy().into_owned();
                            let lower = name.to_ascii_lowercase();
                            if lower.ends_with(".crdownload")
                                || lower.ends_with(".tmp")
                                || lower.ends_with(".part")
                                || seen.contains(&lower)
                            {
                                continue;
                            }
                            let Ok(meta) = entry.metadata() else { continue };
                            let size = meta.len();
                            let updated_at = meta_mtime_ms(&meta);
                            seen.insert(lower);
                            list.push(BrowserDownload {
                                id: format!("disk:{name}"),
                                name,
                                url: String::new(),
                                state: "completed".into(),
                                path: Some(entry.path().to_string_lossy().into_owned()),
                                received_bytes: size,
                                total_bytes: size,
                                updated_at,
                            });
                        }
                    }
                }
                list.sort_by(|a, b| {
                    (a.state != "inProgress")
                        .cmp(&(b.state != "inProgress"))
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                });
                Ok(json!({
                    "dir": dir.display().to_string(),
                    "downloads": list,
                }))
            }
            "delete" => {
                let id = p["id"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let name = p["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let matched_live = id.and_then(|gid| {
                    live.as_ref()
                        .and_then(|b| b.view_state().downloads.into_iter().find(|d| d.guid == gid))
                });
                let full_path = if let Some(rec) = matched_live {
                    if rec.state != "completed" {
                        if let Some(b) = live {
                            b.clear_download(Some(&rec.guid), None);
                        }
                        return Ok(json!({ "ok": true }));
                    }
                    if let Some(rec_path) = rec.path.as_deref().map(Path::new) {
                        let canon_dir = dir.canonicalize().ok();
                        let canon_parent = rec_path.parent().and_then(|p| p.canonicalize().ok());
                        if canon_dir.is_some() && canon_parent == canon_dir {
                            if let Ok(meta) = std::fs::symlink_metadata(rec_path) {
                                if !meta.file_type().is_file() {
                                    return Err(AppError::coded(
                                        error_codes::INVALID_PARAMS,
                                        "browser.downloadNotRegularFile",
                                        "Target is not a regular file",
                                    )
                                    .into());
                                }
                                remove_file_retry(rec_path)?;
                            }
                            Some(rec_path.to_string_lossy().into_owned())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else if let Some(n) = name {
                    if !is_safe_download_name(n) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "browser.invalidFileName",
                            "Invalid file name",
                        )
                        .into());
                    }
                    let target = dir.join(n);
                    let canon_dir = dir.canonicalize().ok();
                    let canon_parent = target.parent().and_then(|p| p.canonicalize().ok());
                    if canon_dir.is_some() && canon_parent != canon_dir {
                        return Err(AppError::forbidden(
                            "browser.downloadPathOutsideDir",
                            "File path is outside the downloads directory",
                        )
                        .into());
                    }
                    if let Ok(meta) = std::fs::symlink_metadata(&target) {
                        if !meta.file_type().is_file() {
                            return Err(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "browser.downloadNotRegularFile",
                                "Target is not a regular file",
                            )
                            .into());
                        }
                        remove_file_retry(&target)?;
                    }
                    Some(target.to_string_lossy().into_owned())
                } else {
                    None
                };
                if let Some(b) = live {
                    b.clear_download(id, full_path.as_deref());
                }
                Ok(json!({ "ok": true }))
            }
            "clear" => {
                let mut active_names = std::collections::HashSet::<String>::new();
                if let Some(b) = live.as_ref() {
                    for d in b.view_state().downloads {
                        if d.state == "inProgress" {
                            active_names.insert(d.name.to_ascii_lowercase());
                            active_names.insert(d.guid.to_ascii_lowercase());
                        }
                    }
                }
                if dir.exists() {
                    if let Ok(entries) = std::fs::read_dir(&dir) {
                        for entry in entries.flatten() {
                            let Ok(ft) = entry.file_type() else { continue };
                            if !ft.is_file() {
                                continue;
                            }
                            let name = entry.file_name().to_string_lossy().into_owned();
                            let lower = name.to_ascii_lowercase();
                            if lower.ends_with(".crdownload") || active_names.contains(&lower) {
                                continue;
                            }
                            let _ = std::fs::remove_file(entry.path());
                        }
                    }
                }
                if let Some(b) = live {
                    b.clear_download(None, None);
                }
                Ok(json!({ "ok": true }))
            }
            _ => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "browser.unknownDownloadAction",
                    format!("Unknown download action: {action}"),
                )
                .param("action", action)
                .into());
            }
        }
    }

    /// Ensure CDP Chrome is running and return the local debugging port + current target inspector URL.
    pub async fn session_devtools(&self, sid: &str, settings: &DaemonSettings) -> Result<Value> {
        let slot = self.slot(sid)?;
        let (b, _) = ensure(&slot, settings).await?;
        let (port, target_id) = b.devtools_target().ok_or_else(|| {
            AppError::i18n(
                "browser.devtoolsUnavailable",
                "Unable to obtain DevTools URL for the current tab",
            )
        })?;
        Ok(json!({
            "port": port,
            "targetId": target_id,
            "url": format!("http://127.0.0.1:{port}/devtools/inspector.html?ws=127.0.0.1:{port}/devtools/page/{target_id}"),
        }))
    }

    /// Page size from the live view's size menu: `{width, height}`, `{device}`, or neither for the default
    pub async fn view_size(&self, sid: &str, p: &Value, settings: &DaemonSettings) -> Result<()> {
        let slot = self.slot(sid)?;
        let (b, _) = ensure(&slot, settings).await?;
        let size = match (p["width"].as_u64(), p["height"].as_u64()) {
            (Some(w), Some(h)) => Some((w as u32, h as u32)),
            _ => None,
        };
        let note = b.set_view_size(size, p["device"].as_str().filter(|d| !d.is_empty())).await;
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        *slot.note.lock().unwrap() = Some(note?);
        slot.tick();
        Ok(())
    }

    /// Page zoom from the live view (`0.25..=3.0`).
    pub async fn view_zoom(&self, sid: &str, zoom: f64, settings: &DaemonSettings) -> Result<()> {
        let slot = self.slot(sid)?;
        let (b, _) = ensure(&slot, settings).await?;
        let note = b.set_view_zoom(zoom).await;
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        *slot.note.lock().unwrap() = Some(note?);
        slot.tick();
        Ok(())
    }

    /// Restart the session's browser headed (a real window on this host) or headless, keeping the profile and
    /// reopening the tabs. Unsent form data, page script state and sessionStorage are lost; the AI is told its refs
    /// are gone
    pub async fn restart(&self, sid: &str, headless: bool, settings: &DaemonSettings) -> Result<()> {
        let slot = self.slot(sid)?;
        if !headless && !yi_browser::has_display() && !cfg!(target_os = "linux") {
            return Err(AppError::unsupported(
                "browser.noDisplayForHeaded",
                "This host has no graphical display and cannot open the browser in windowed mode",
            )
            .into());
        }
        let mut guard = slot.browser.lock().await;
        let old = guard.take().filter(|b| b.alive());
        let tabs: Vec<(String, bool)> = old.as_ref().map(|b| b.tab_list().into_iter().map(|(_, url, _, cur)| (url, cur)).collect()).unwrap_or_default();
        slot.live.lock().unwrap().take();
        if let Some(b) = old {
            b.close().await;
        }
        let was = slot.headless.swap(headless, Ordering::SeqCst);
        let browser = match launch(&slot, settings).await {
            Ok(b) => b,
            Err(e) => {
                slot.headless.store(was, Ordering::SeqCst);
                slot.tick();
                return Err(e);
            }
        };
        *guard = Some(browser.clone());
        slot.started.store(true, Ordering::SeqCst);
        drop(guard);
        // Reopen the pages: the first in the existing tab, the rest as new tabs, then select the one that was current
        let pages: Vec<&(String, bool)> = tabs.iter().filter(|(u, _)| u.starts_with("http://") || u.starts_with("https://")).collect();
        let mut current = None;
        for (i, (url, cur)) in pages.iter().enumerate() {
            let r = if i == 0 { browser.call("browser_open", &json!({"url": url})).await } else { browser.call("browser_tabs", &json!({"action": "new", "url": url})).await };
            if r.is_ok() && *cur {
                current = browser.tab_list().into_iter().find(|t| t.3).map(|t| t.0);
            }
        }
        if let Some(id) = current {
            let _ = browser.call("browser_tabs", &json!({"action": "select", "tab": id})).await;
        }
        let mode = if headless { "headless mode (live view panel)" } else { "windowed mode (real window on host)" };
        *slot.note.lock().unwrap() = Some(format!("The browser was restarted in {mode} and reopened its tabs: previous refs are invalid and unsent form input was lost—run browser_snapshot before continuing"));
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        slot.tick();
        Ok(())
    }

    /// A person's input on the live view
    pub async fn input(&self, sid: &str, events: &[Value]) -> Result<()> {
        let slot = self.slot(sid)?;
        let b = slot.live().ok_or_else(|| {
            AppError::i18n("browser.notRunning", "Browser is not running")
        })?;
        if events.len() > 200 {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "browser.tooManyInputEvents",
                "Too many input events",
            )
            .into());
        }
        for ev in events {
            b.human_input(ev)?;
        }
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        Ok(())
    }

    /// Toggle Design Mode element inspection overlay in a session's browser.
    pub async fn inspect_toggle(&self, sid: &str, enabled: bool) -> Result<Value> {
        let slot = self.slot(sid)?;
        let b = slot.live().ok_or_else(|| {
            AppError::i18n("browser.notRunning", "Browser is not running")
        })?;
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        b.inspect_toggle(enabled).await
    }

    /// Pick and inspect the DOM element at viewport coordinates `(x, y)` in a session's browser.
    pub async fn inspect_pick(&self, sid: &str, x: f64, y: f64) -> Result<Value> {
        let slot = self.slot(sid)?;
        let b = slot.live().ok_or_else(|| {
            AppError::i18n("browser.notRunning", "Browser is not running")
        })?;
        *slot.last_used.lock().unwrap() = Some(Instant::now());
        b.inspect_pick(x, y).await
    }

    /// Settings changed: browsers launched with another executable or allowlist close, the next call starts new ones
    pub fn settings_changed(&self, old: &DaemonSettings, new: &DaemonSettings) {
        if launch_policy(&old.browser) == launch_policy(&new.browser) {
            return;
        }
        let slots: Vec<Arc<Slot>> = self.grants.lock().unwrap().values().map(|g| g.slot.clone()).collect();
        for slot in slots {
            if slot.live().is_none() {
                continue;
            }
            *slot.note.lock().unwrap() = Some("Host browser settings changed and the browser will restart with the new settings: previous tabs and refs are no longer valid".into());
            tokio::spawn(async move {
                let b = slot.browser.lock().await.take();
                slot.live.lock().unwrap().take();
                if let Some(b) = b {
                    b.close().await;
                }
                slot.tick();
            });
        }
    }

    /// Watch a session's browser on one connection. Frames: only the latest is kept, one in flight until acked
    /// (or ACK_TIMEOUT), at most `max_fps`. Status: on every change, deduplicated
    pub fn attach(&self, hub: Arc<crate::hub::Hub>, sid: &str, opts: ViewOpts, out: mpsc::Sender<String>) -> Result<View> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let slot = self.slot(sid)?;
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        slot.viewers.lock().unwrap().insert(id, CastConfig { max_width: opts.max_width, max_height: opts.max_width, quality: opts.quality });
        slot.apply_cast();
        slot.tick();
        let (ack, mut acks) = watch::channel(0u64);
        let weak = Arc::downgrade(&slot);
        let view_slot = weak.clone();
        let sid = sid.to_string();
        let mut frames = slot.frames.subscribe();
        let mut ticks = slot.ticks.subscribe();
        drop(slot);
        let task = tokio::spawn(async move {
            let interval = Duration::from_millis(1000 / opts.max_fps.max(1) as u64);
            let mut last_status = Value::Null;
            let mut last_sent: Option<tokio::time::Instant> = None;
            let mut in_flight: Option<u64> = None;
            frames.mark_changed();
            ticks.mark_changed();
            loop {
                tokio::select! {
                    r = ticks.changed() => {
                        if r.is_err() { break }
                        // Coalesce bursts of page events
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        ticks.borrow_and_update();
                        let Some(slot) = weak.upgrade() else { break };
                        let st = hub.browsers.view_status(&sid, &slot);
                        let open = st["enabled"] == true;
                        if st != last_status {
                            let line = serde_json::to_string(&yi_proto::Notification {
                                method: yi_proto::methods::EV_BROWSER_STATUS.into(),
                                params: st.clone(),
                            }).unwrap_or_default();
                            if !matches!(tokio::time::timeout(Duration::from_secs(5), out.send(line)).await, Ok(Ok(()))) {
                                break;
                            }
                            last_status = st;
                        }
                        if !open { break }
                    }
                    r = frames.changed() => {
                        if r.is_err() { break }
                        if let Some(seq) = in_flight {
                            let _ = tokio::time::timeout(ACK_TIMEOUT, acks.wait_for(|a| *a >= seq)).await;
                        }
                        if let Some(t) = last_sent {
                            tokio::time::sleep_until(t + interval).await;
                        }
                        let Some(f) = frames.borrow_and_update().clone() else { continue };
                        let params = json!({"sessionId": sid, "seq": f.seq, "data": f.frame.data, "metadata": f.frame.metadata});
                        let line = serde_json::to_string(&yi_proto::Notification {
                            method: yi_proto::methods::EV_BROWSER_FRAME.into(),
                            params,
                        }).unwrap_or_default();
                        match out.try_send(line) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                        in_flight = Some(f.seq);
                        last_sent = Some(tokio::time::Instant::now());
                    }
                }
            }
        });
        Ok(View { task, ack, slot: view_slot, id })
    }

    fn view_status(&self, sid: &str, slot: &Arc<Slot>) -> Value {
        let (enabled, paused) = {
            let grants = self.grants.lock().unwrap();
            match grants.get(sid).filter(|g| Arc::ptr_eq(&g.slot, slot)) {
                Some(g) => (!slot.closed.load(Ordering::SeqCst), g.paused),
                None => (false, false),
            }
        };
        let b = slot.live();
        let v = b.as_ref().map(|b| b.view_state());
        json!({
            "sessionId": sid,
            "enabled": enabled,
            "paused": paused,
            "running": b.is_some(),
            "headless": slot.headless.load(Ordering::SeqCst),
            "url": v.as_ref().map(|v| v.url.clone()).unwrap_or_default(),
            "title": v.as_ref().map(|v| v.title.clone()).unwrap_or_default(),
            "loading": v.as_ref().is_some_and(|v| v.loading),
            "tabs": v.as_ref().map(|v| v.tabs.iter().map(|(id, url, title, current)| json!({"id": id, "url": url, "title": title, "current": current})).collect::<Vec<_>>()).unwrap_or_default(),
            "dialog": v.as_ref().and_then(|v| v.dialog.as_ref()).map(|d| json!({"kind": d.kind, "message": d.message, "defaultPrompt": d.default_prompt})),
            "frame": v.as_ref().and_then(|v| v.frame.clone()),
            "busy": v.as_ref().and_then(|v| v.busy.clone()),
            "pointer": v.as_ref().and_then(|v| v.pointer.as_ref()).map(|p| json!({"x": p.x, "y": p.y, "clicks": p.clicks})),
            "device": v.as_ref().and_then(|v| v.device.clone()),
            "zoom": v.as_ref().map(|v| v.zoom).unwrap_or(1.0),
            "minZoom": v.as_ref().map(|v| v.min_zoom).unwrap_or(0.25),
            "maxZoom": v.as_ref().map(|v| v.max_zoom).unwrap_or(3.0),
            "downloadsDir": slot.downloads.display().to_string(),
            "downloads": v.as_ref().map(|v| v.downloads.iter().map(|d| json!({
                "id": d.guid,
                "name": d.name,
                "url": d.url,
                "state": d.state,
                "path": d.path,
                "receivedBytes": d.received_bytes,
                "totalBytes": d.total_bytes,
                "updatedAt": d.updated_at,
            })).collect::<Vec<_>>()).unwrap_or_default(),
        })
    }
}

/// Per-connection limits of a live view
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewOpts {
    pub max_fps: u32,
    pub max_width: u32,
    pub quality: u32,
}

impl ViewOpts {
    /// Local connections get full frames; SSH and relay connections share the link with the chat, so they default to
    /// 2 fps at 640 px (~9 KB per 640×360 frame at quality 20)
    pub fn new(local: bool, p: &Value) -> Self {
        let (fps, width, quality) = if local { (30, 2560, 80) } else { (2, 640, 40) };
        let get = |k: &str, d: u32, lo: u32, hi: u32| p[k].as_u64().map(|v| (v as u32).clamp(lo, hi)).unwrap_or(d);
        ViewOpts { max_fps: get("maxFps", fps, 1, 30), max_width: get("maxWidth", width, 320, 2560), quality: get("quality", quality, 20, 90) }
    }
}

/// One connection watching one session's browser; dropping it stops the frames
pub struct View {
    task: tokio::task::JoinHandle<()>,
    ack: watch::Sender<u64>,
    slot: Weak<Slot>,
    id: u64,
}

impl View {
    pub fn ack(&self, seq: u64) {
        self.ack.send_modify(|a| *a = (*a).max(seq));
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(slot) = self.slot.upgrade() {
            slot.viewers.lock().unwrap().remove(&self.id);
            slot.apply_cast();
            slot.tick();
        }
    }
}

/// The session's browser, started if needed. true: it was started again after an earlier one went away
async fn ensure(slot: &Arc<Slot>, settings: &DaemonSettings) -> Result<(Arc<Browser>, bool)> {
    let _pguard = match slot.profile_lock.as_ref() {
        Some(l) => Some(l.lock().await),
        None => None,
    };
    let mut guard = slot.browser.lock().await;
    // A hung browser (socket open, no answers) or one whose process exited is replaced
    if let Some(b) = guard.as_ref() {
        if b.healthy().await {
            return Ok((b.clone(), false));
        }
    }
    if let Some(dead) = guard.take() {
        dead.close().await;
    }
    let browser = launch(slot, settings).await?;
    *guard = Some(browser.clone());
    let restarted = slot.started.swap(true, Ordering::SeqCst);
    Ok((browser, restarted))
}

async fn launch(slot: &Arc<Slot>, settings: &DaemonSettings) -> Result<Arc<Browser>> {
    let exe = find(settings).ok_or_else(err_browser_missing)?;
    let mut options = LaunchOptions::new(exe, slot.profile.clone(), slot.headless.load(Ordering::SeqCst));
    options.allowed_domains = clean_domains(&settings.browser.allowed_domains);
    options.ignore_https_errors = settings.browser.ignore_https_errors;
    options.hi_dpi = settings.browser.hi_dpi;
    options.download_dir = Some(slot.downloads.clone());
    let prepare = |cmd: &mut tokio::process::Command| crate::proctree::prepare(cmd);
    let attach = |child: &tokio::process::Child| -> Box<dyn std::any::Any + Send + Sync> { Box::new(crate::proctree::Tree::attach(child)) };
    let browser = Arc::new(Browser::launch(options, Hooks { prepare: &prepare, attach: &attach }).await.map_err(|e| {
        if slot.persistent && e.to_string().contains("in use by another browser process") {
            err_profile_busy().into()
        } else {
            e
        }
    })?);
    *slot.live.lock().unwrap() = Some(browser.clone());
    *slot.last_used.lock().unwrap() = Some(Instant::now());
    let seed_path = slot.profile.join(COOKIE_SEED_FILE);
    if let Ok(bytes) = std::fs::read(&seed_path) {
        let _ = std::fs::remove_file(&seed_path);
        if let Ok(list) = serde_json::from_slice::<Vec<BrowserCookie>>(&bytes) {
            let raw: Vec<RawCookie> = list.into_iter().map(raw_cookie).collect();
            if !raw.is_empty() {
                let _ = browser.cookies_import_raw(&raw).await;
            }
        }
    }
    forward(slot, &browser);
    browser.set_screencast(slot.cast());
    slot.tick();
    // Idle cleanup for this browser: headless, nobody calling and nobody watching (headed sessions stay alive)
    let weak = Arc::downgrade(slot);
    let mine = Arc::downgrade(&browser);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let (Some(slot), Some(b)) = (weak.upgrade(), mine.upgrade()) else { break };
            if !b.alive() {
                slot.tick();
                break;
            }
            let idle = b.headless() && slot.viewers.lock().unwrap().is_empty() && slot.last_used.lock().unwrap().is_some_and(|t| t.elapsed() > IDLE);
            if idle {
                let mut guard = slot.browser.lock().await;
                if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &b)) {
                    guard.take();
                    drop(guard);
                    slot.live.lock().unwrap().take();
                    b.close().await;
                    slot.tick();
                }
                break;
            }
        }
    });
    Ok(browser)
}

/// Frames and status changes of one browser, onto its slot
fn forward(slot: &Arc<Slot>, b: &Arc<Browser>) {
    let weak = Arc::downgrade(slot);
    let mut frames = b.frames();
    let mut changes = b.changes();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                r = frames.changed() => {
                    if r.is_err() { break }
                    let f = frames.borrow_and_update().clone();
                    let Some(slot) = weak.upgrade() else { break };
                    if let Some(frame) = f {
                        let seq = slot.seq.fetch_add(1, Ordering::SeqCst) + 1;
                        slot.frames.send_replace(Some(Arc::new(ViewFrame { seq, frame })));
                    }
                }
                r = changes.changed() => {
                    if r.is_err() { break }
                    changes.borrow_and_update();
                    let Some(slot) = weak.upgrade() else { break };
                    slot.tick();
                }
            }
        }
        if let Some(slot) = weak.upgrade() {
            slot.tick();
        }
    });
}

/// Close a revoked grant's browser in the background, then delete its profile (unless a new grant of the same
/// session reuses the directory, which then starts empty from `configure`)
fn close_slot(slot: Arc<Slot>, delete_profile: bool) {
    let close = async move {
        let browser = slot.browser.lock().await.take();
        slot.live.lock().unwrap().take();
        if let Some(b) = browser {
            b.close().await;
        }
        slot.tick();
        if delete_profile && !slot.persistent {
            // Chrome may hold files for a moment after exiting
            for _ in 0..10 {
                let dir = &slot.profile;
                if !dir.exists() || std::fs::remove_dir_all(dir).is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
    };
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(close);
    }
}

/// What the timeline shows next to the tool name
fn label(tool: &str, a: &Value) -> String {
    let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
    let text = match tool {
        "browser_open" => match a["action"].as_str() {
            Some(act) if act != "goto" => act.to_string(),
            _ => s("url"),
        },
        "browser_tabs" => [s("action"), s("tab"), s("url")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" "),
        "browser_press" => s("key"),
        "browser_get" => [s("what"), s("ref")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" "),
        "browser_wait" => ["load", "url", "text", "ref"].iter().map(|k| s(k)).find(|x| !x.is_empty()).or_else(|| a["ms"].as_u64().map(|m| format!("{m} ms"))).unwrap_or_default(),
        "browser_dialog" => s("action"),
        "browser_find" => [s("by"), s("value"), s("name")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" "),
        "browser_drag" => format!("{} → {}", s("from"), s("to")),
        "browser_cookies" | "browser_storage" => [s("action"), s("kind"), s("name"), s("key")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" "),
        "browser_network" => [s("action"), s("id"), s("url"), s("filter")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" "),
        // Never the password of credentials, nor header values
        "browser_set" => a.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>().join(" ")).unwrap_or_default(),
        _ => {
            let r = s("ref");
            if r.is_empty() { s("selector") } else { r }
        }
    };
    crate::util::truncate(&text, 200)
}

fn proto_cookie(c: RawCookie) -> BrowserCookie {
    BrowserCookie {
        name: c.name,
        value: c.value,
        domain: c.domain,
        path: c.path,
        expires: c.expires,
        http_only: c.http_only,
        secure: c.secure,
        same_site: c.same_site,
        partition_key: c.partition_key,
    }
}

fn raw_cookie(c: BrowserCookie) -> RawCookie {
    RawCookie {
        name: c.name,
        value: c.value,
        domain: c.domain,
        path: c.path,
        expires: c.expires,
        http_only: c.http_only,
        secure: c.secure,
        same_site: c.same_site,
        partition_key: c.partition_key,
    }
}

fn save_image(sid: &str, png: &[u8], mime: &str) -> Result<ImageRef> {
    let id = format!("{IMAGE_PREFIX}{}.{}", uuid::Uuid::new_v4(), if mime == "image/jpeg" { "jpg" } else { "png" });
    let path = crate::paths::base_dir().join("uploads").join(sid).join(&id);
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(path, png)?;
    crate::computer_use::prune_images(sid, IMAGE_PREFIX);
    Ok(ImageRef { id, mime_type: mime.into() })
}

/// Same rule as the computer-use proxy: --home only when the daemon itself runs with YI_CONSOLE_HOME
fn proxy_args(home: Option<std::ffi::OsString>, sid: &str, ticket: &std::path::Path) -> Vec<String> {
    crate::mcp::proxy_args(home, "browser-mcp", sid, &[], ticket)
}

/// `yi-agentd browser-mcp`: the stdio MCP server the AI tool starts
pub fn proxy_main(args: &[String]) -> Result<()> {
    run_stdio_proxy(
        args,
        StdioProxyConfig {
            method: yi_proto::methods::BROWSER_USE_MCP,
            timeout_secs: CALL_TIMEOUT.as_secs() + 30,
            missing_ticket_err: "Missing browser connection ticket",
            invalid_ticket_err: "Invalid browser connection ticket",
            require_server: false,
        },
    )
}

/// Claude / Codex system prompt addition when the session has the browser (the MCP entry is in their arguments)
pub fn model_hint(extra_args: &[String]) -> &'static str {
    if extra_args.iter().any(|a| a.contains(SERVER)) {
        crate::guides::BROWSER_MODEL_HINT
    } else {
        ""
    }
}

/// ACP tools take no system prompt: sent with the first prompt after each launch that has the server
pub fn acp_notice() -> &'static str {
    crate::guides::BROWSER_ACP_NOTICE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tickets and profiles go under the data directory: keep tests out of the real one
    fn isolate() {
        std::env::set_var("YI_CONSOLE_HOME", std::env::temp_dir().join(format!("yi-browser-test-{}", std::process::id())));
    }

    fn settings_with_browser(dir: &std::path::Path) -> DaemonSettings {
        isolate();
        let exe = dir.join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
        std::fs::write(&exe, b"").unwrap();
        let mut s = DaemonSettings::default();
        s.browser.executable_path = Some(exe.to_string_lossy().into_owned());
        s
    }

    #[test]
    fn proxy_args_follow_daemon_home() {
        let t = std::path::Path::new("t.json");
        assert_eq!(proxy_args(None, "s1", t), ["browser-mcp", "--session", "s1", "--ticket-file", "t.json"]);
        assert_eq!(&proxy_args(Some("/x".into()), "s1", t)[..3], ["--home", "/x", "browser-mcp"]);
    }

    #[test]
    fn hints_only_with_the_server() {
        assert_eq!(model_hint(&["--mcp-config".into(), "{}".into()]), "");
        assert!(model_hint(&["-c".into(), "mcp_servers.yi_browser={}".into()]).contains("YI_BROWSER_PAGE_CONTENT"));
        assert!(acp_notice().starts_with("<system-reminder>"));
    }

    #[test]
    fn labels() {
        assert_eq!(label("browser_open", &json!({"url": "https://a.test"})), "https://a.test");
        assert_eq!(label("browser_open", &json!({"action": "back"})), "back");
        assert_eq!(label("browser_click", &json!({"ref": "e3"})), "e3");
        assert_eq!(label("browser_wait", &json!({"ms": 500})), "500 ms");
        assert_eq!(label("browser_tabs", &json!({"action": "select", "tab": "t2"})), "select t2");
        assert_eq!(label("browser_click", &json!({"selector": "#go"})), "#go");
        let l = label("browser_set", &json!({"credentials": {"username": "u", "password": "secret"}}));
        assert!(!l.contains("secret") && l.contains("credentials"), "{l}");
    }

    #[tokio::test]
    async fn grants_pause_resume_stop_and_authorize_claude() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_with_browser(home.path());
        let b = Browsers::new();
        let sid = format!("test-{}", uuid::Uuid::new_v4());
        assert!(b.configure(&sid, &DaemonSettings { browser: yi_proto::BrowserSettings { executable_path: Some(home.path().join("none").to_string_lossy().into()), ..Default::default() }, ..Default::default() }).is_err());
        b.configure(&sid, &settings).unwrap();
        let ticket = b.grants.lock().unwrap()[&sid].ticket.clone();
        assert!(b.check(&sid, "wrong", false).is_err());
        assert!(b.authorizes(&sid, "mcp__yi_browser__browser_guide"));
        assert!(b.authorizes(&sid, "mcp__yi_browser__browser_call"));
        assert!(b.authorizes(&sid, "mcp__yi_browser__browser_click"));
        assert!(b.authorizes(&sid, "mcp__yi_browser__browser_eval"));
        assert!(!b.authorizes(&sid, "mcp__yi_browser__browser_nope"));
        assert!(!b.authorizes(&sid, "mcp__yi_computer_use__click"));
        assert_eq!(tool_names().collect::<Vec<_>>(), vec!["browser_guide", "browser_call"]);
        assert!(b.mcp_config(&sid).unwrap()["args"].as_array().unwrap().iter().any(|a| a == "browser-mcp"));
        let watch = b.cancel.subscribe();
        b.change(&sid, "pause").unwrap();
        assert!(!b.authorizes(&sid, "mcp__yi_browser__browser_click"));
        assert!(b.check(&sid, &ticket, true).err().unwrap().to_string().contains("paused"));
        assert!(b.check(&sid, &ticket, false).is_ok());
        b.resume_if_paused(&sid);
        assert!(b.check(&sid, &ticket, true).is_ok());
        // Stopping another session cancels nothing here
        b.change("other", "stop").unwrap();
        assert_eq!(watch.borrow().get("other"), None);
        b.change(&sid, "stop").unwrap();
        assert!(b.mcp_config(&sid).is_none() && !b.enabled(&sid));
        assert!(b.check(&sid, &ticket, false).err().unwrap().to_string().contains("turned off"));
        assert!(!ticket_path(&sid).exists());
    }

    #[test]
    fn view_limits_follow_the_connection() {
        assert_eq!(ViewOpts::new(true, &json!({})), ViewOpts { max_fps: 30, max_width: 2560, quality: 80 });
        assert_eq!(ViewOpts::new(false, &json!({})), ViewOpts { max_fps: 2, max_width: 640, quality: 40 });
        assert_eq!(ViewOpts::new(false, &json!({"maxFps": 500, "maxWidth": 10, "quality": 75})), ViewOpts { max_fps: 30, max_width: 320, quality: 75 });
        assert_eq!(clean_domains(&[" https://Example.com/ ".into(), "".into(), "*.a.dev".into()]), ["example.com", "*.a.dev"]);
    }

    #[tokio::test]
    async fn persistent_profile_is_one_session_at_a_time() {
        let home = tempfile::tempdir().unwrap();
        let mut settings = settings_with_browser(home.path());
        settings.browser.persistent_profile = true;
        let b = Browsers::new();
        let (s1, s2) = (format!("p1-{}", uuid::Uuid::new_v4()), format!("p2-{}", uuid::Uuid::new_v4()));
        b.configure(&s1, &settings).unwrap();
        assert!(b.grants.lock().unwrap()[&s1].slot.persistent);
        assert!(b.configure(&s2, &settings).unwrap_err().to_string().contains("another session"));
        // With an allowlist the shared profile is not used
        settings.browser.allowed_domains = vec!["a.test".into()];
        b.configure(&s2, &settings).unwrap();
        assert!(!b.grants.lock().unwrap()[&s2].slot.persistent);
        b.change(&s1, "stop").unwrap();
        b.change(&s2, "stop").unwrap();
    }

    #[tokio::test]
    async fn plan_mode_and_unknown_tools_are_refused_without_starting_a_browser() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_with_browser(home.path());
        let (hub, _em, _rx) = crate::hub::test_emitter();
        *hub.settings.write().unwrap() = settings.clone();
        crate::hub::test_set_permission_mode(&hub, "s", "plan");
        hub.browsers.configure("s", &settings).unwrap();
        let ticket = hub.browsers.grants.lock().unwrap()["s"].ticket.clone();
        let call = |name: &str, args: Value| json!({"method": "tools/call", "params": {"name": name, "arguments": args}});
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_click", json!({"ref": "e1"}))).await.unwrap();
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("Read-only plan mode"));
        // 2-tool browser_call enforces the exact same plan mode and denied category policies (accepting bare and prefixed names)
        let r2 = hub.browsers.mcp(&hub, "s", &ticket, call("browser_call", json!({"action": "click", "args": {"ref": "e1"}}))).await.unwrap();
        assert_eq!(r2["isError"], true);
        assert!(r2["content"][0]["text"].as_str().unwrap().contains("Read-only plan mode"));
        let bad_action = hub.browsers.mcp(&hub, "s", &ticket, call("browser_call", json!({"action": "nope"}))).await.unwrap();
        assert_eq!(bad_action["isError"], true);
        assert!(hub.browsers.mcp(&hub, "s", &ticket, call("browser_nope", json!({}))).await.is_err());
        // Plan mode refuses eval too; denied categories are refused in every mode
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_eval", json!({"expression": "1"}))).await.unwrap();
        assert!(r["content"][0]["text"].as_str().unwrap().contains("Read-only plan mode"));
        crate::hub::test_set_permission_mode(&hub, "s", "default");
        hub.settings.write().unwrap().browser.denied_actions = vec!["eval".into()];
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_call", json!({"action": "browser_eval", "args": {"expression": "1"}}))).await.unwrap();
        assert!(r["content"][0]["text"].as_str().unwrap().contains("category 'eval'"), "{r}");
        assert!(hub.browsers.mcp(&hub, "s", "stale", call("browser_snapshot", json!({}))).await.is_err());
        let list = hub.browsers.mcp(&hub, "s", &ticket, json!({"method": "tools/list"})).await.unwrap();
        let list_names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(list_names, vec!["browser_guide", "browser_call"]);
        assert!(serde_json::to_vec(&list).unwrap().len() < 2048);
        let init = hub.browsers.mcp(&hub, "s", &ticket, json!({"method": "initialize", "params": {}})).await.unwrap();
        assert_eq!(init["serverInfo"]["version"], yi_proto::DAEMON_VERSION);
        assert!(init["instructions"].as_str().unwrap().contains("YI_BROWSER_PAGE_CONTENT"));
        assert!(init["instructions"].as_str().unwrap().contains("browser_guide"));
        assert!(init["instructions"].as_str().unwrap().contains("browser_call"));
        let g = hub.browsers.mcp(&hub, "s", &ticket, call("browser_guide", json!({"topic": "network"}))).await.unwrap();
        assert_eq!(g["isError"], false);
        let gtext = g["content"][0]["text"].as_str().unwrap();
        assert!(gtext.contains(yi_proto::DAEMON_VERSION) && gtext.contains("browser_network"));
        // Per-action schema inspection (accepts bare and prefixed names) and directory listing
        let gs = hub.browsers.mcp(&hub, "s", &ticket, call("browser_guide", json!({"action": "network"}))).await.unwrap();
        assert_eq!(gs["isError"], false);
        assert_eq!(gs["structuredContent"]["action"], "browser_network");
        assert!(gs["structuredContent"]["inputSchema"]["properties"].get("filter").is_some());
        let gall = hub.browsers.mcp(&hub, "s", &ticket, call("browser_guide", json!({"action": "all"}))).await.unwrap();
        assert_eq!(gall["isError"], false);
        assert_eq!(gall["structuredContent"]["actions"].as_array().unwrap().len(), yi_browser::tool_names().count());
        let bad_guide_act = hub.browsers.mcp(&hub, "s", &ticket, call("browser_guide", json!({"action": "nope"}))).await.unwrap();
        assert_eq!(bad_guide_act["isError"], true);
        let bad = hub.browsers.mcp(&hub, "s", &ticket, call("browser_guide", json!({"topic": "nope"}))).await.unwrap();
        assert_eq!(bad["isError"], true);
        let res = hub.browsers.mcp(&hub, "s", &ticket, json!({"method": "resources/read", "params": {"uri": "yi://browser/guide/emulation"}})).await.unwrap();
        assert!(res["contents"][0]["text"].as_str().unwrap().contains("browser_set"));
        // Calling browser_guide never launches Chrome
        assert!(hub.browsers.grants.lock().unwrap()["s"].slot.live().is_none());
        hub.browsers.change("s", "stop").unwrap();
    }

    #[test]
    fn parse_browser_call_handles_nested_and_flattened_args() {
        // Nested args preserves inner `action` field (e.g. browser_tabs action="list")
        let (act, args) = parse_browser_call(&json!({
            "action": "tabs",
            "args": {"action": "list", "toolSummary": "strip"}
        }))
        .unwrap();
        assert_eq!(act, "browser_tabs");
        assert_eq!(args, json!({"action": "list"}));

        // Prefixed action and flattened top-level args fallback
        let (act2, args2) = parse_browser_call(&json!({"action": "browser_open", "url": "https://a.test"})).unwrap();
        assert_eq!(act2, "browser_open");
        assert_eq!(args2, json!({"url": "https://a.test"}));

        assert!(parse_browser_call(&json!({})).is_err());
        assert!(parse_browser_call(&json!({"action": "browser_guide"})).is_err());
        assert!(parse_browser_call(&json!({"action": "nope"})).is_err());
        assert!(parse_browser_call(&json!({"action": "open", "args": "bad"})).is_err());
    }

    /// With a real Chrome / Edge: `YI_BROWSER_E2E=1 cargo test -p yi-agentd browser::tests::gateway_e2e`
    #[tokio::test]
    async fn gateway_e2e_with_a_real_browser() {
        if std::env::var("YI_BROWSER_E2E").is_err() {
            eprintln!("skipped: set YI_BROWSER_E2E=1");
            return;
        }
        isolate();
        let settings = DaemonSettings::default();
        assert!(find(&settings).is_some(), "no browser on this machine");
        let (hub, _em, _rx) = crate::hub::test_emitter();
        hub.browsers.configure("s", &settings).unwrap();
        let ticket = hub.browsers.grants.lock().unwrap()["s"].ticket.clone();
        let call = |name: &str, args: Value| json!({"method": "tools/call", "params": {"name": name, "arguments": args}});
        let page = "data:text/html,x";
        // Only http(s): the error reaches the model as a tool error, not an MCP failure
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_open", json!({"url": page}))).await.unwrap();
        assert_eq!(r["isError"], true, "{r}");
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_snapshot", json!({"interactive": false}))).await.unwrap();
        let text = r["content"][0]["text"].as_str().unwrap().to_string();
        let nonce = hub.browsers.grants.lock().unwrap()["s"].nonce.clone();
        assert!(text.contains(&format!("YI_BROWSER_PAGE_CONTENT nonce={nonce}")), "{text}");
        crate::hub::test_set_tool(&hub, "s", ToolKind::Claude);
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_screenshot", json!({}))).await.unwrap();
        assert_eq!(r["content"][1]["type"], "image", "{r}");
        // Kiro gets the saved file's path instead of an image block
        crate::hub::test_set_tool(&hub, "s", ToolKind::Kiro);
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_screenshot", json!({"full": true}))).await.unwrap();
        assert!(r["content"][1]["text"].as_str().unwrap().contains("Screenshot saved to"), "{r}");
        assert!(!r.to_string().contains("\"image\""), "{r}");
        let status = hub.browser_status(Some("s"));
        assert_eq!(status["running"], true, "{status}");
        // Events: running + completed per call, the screenshot as an artifact, never base64
        let events = hub.store.events_since("s", 0, 100).unwrap();
        let shots: Vec<_> = events.iter().filter_map(|e| match &e.body { EventBody::BrowserUse { tool, status, images, .. } if tool == "browser_screenshot" && status == "completed" => Some(images.clone()), _ => None }).collect();
        assert_eq!(shots.len(), 2);
        let file = crate::paths::base_dir().join("uploads").join("s").join(&shots[0][0].id);
        assert!(std::fs::read(&file).unwrap().starts_with(b"\x89PNG"));
        assert!(events.iter().any(|e| matches!(&e.body, EventBody::BrowserUse { tool, status, .. } if tool == "browser_open" && status == "failed")));
        // Live view on a connection: status and a JPEG frame arrive, the next frame waits for the ack
        let (tx, mut rx) = mpsc::channel::<String>(32);
        let view = hub.browsers.attach(hub.clone(), "s", ViewOpts::new(true, &json!({})), tx).unwrap();
        let (mut got_status, mut frame_seq) = (false, None);
        let deadline = Instant::now() + Duration::from_secs(15);
        while (!got_status || frame_seq.is_none()) && Instant::now() < deadline {
            let Ok(Some(line)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await else { break };
            let n: Value = serde_json::from_str(&line).unwrap();
            match n["method"].as_str().unwrap() {
                "browser.status" => {
                    assert_eq!(n["params"]["enabled"], true, "{n}");
                    got_status |= n["params"]["running"] == true;
                }
                "browser.frame" => {
                    assert!(n["params"]["data"].as_str().unwrap().starts_with("/9j/"));
                    frame_seq = n["params"]["seq"].as_u64();
                }
                m => panic!("{m}"),
            }
        }
        assert!(got_status && frame_seq.is_some(), "status {got_status} frame {frame_seq:?}");
        view.ack(frame_seq.unwrap());
        // While a call runs the viewer hears which tool is busy, and that it ended
        let slow = hub.browsers.mcp(&hub, "s", &ticket, call("browser_wait", json!({"ms": 1500})));
        let watch_busy = async {
            let (mut busy, mut idle_after) = (false, false);
            while let Ok(Some(line)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                let n: Value = serde_json::from_str(&line).unwrap();
                if n["method"] == "browser.frame" {
                    view.ack(n["params"]["seq"].as_u64().unwrap());
                    continue;
                }
                if n["params"]["busy"] == "browser_wait" {
                    busy = true;
                } else if busy && n["params"]["busy"].is_null() {
                    idle_after = true;
                    break;
                }
            }
            (busy, idle_after)
        };
        let (r, (busy, idle_after)) = tokio::join!(slow, watch_busy);
        r.unwrap();
        assert!(busy && idle_after, "busy {busy} then idle {idle_after}");
        assert_eq!(hub.browser_status(Some("s"))["viewers"], 1);
        hub.browsers.input("s", &[json!({"type": "mouse", "event": "move", "x": 10, "y": 10})]).await.unwrap();
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_get", json!({"what": "url"}))).await.unwrap();
        assert!(r["content"][0]["text"].as_str().unwrap().contains("interacted with this browser in live view"), "{r}");
        // Real window and back: the page comes back, the grant stays, and the AI hears its refs are gone
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut c, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = c.read(&mut buf).await;
                let body = "<title>kept</title>kept";
                let _ = c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        let page = format!("http://127.0.0.1:{port}/kept");
        hub.browsers.mcp(&hub, "s", &ticket, call("browser_tabs", json!({"action": "new", "url": page}))).await.unwrap();
        hub.browsers.restart("s", false, &settings).await.unwrap();
        assert_eq!(hub.browser_status(Some("s"))["headless"], false);
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_tabs", json!({"action": "list"}))).await.unwrap();
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("windowed mode") && text.contains(&format!("* t1 {page}")), "{r}");
        hub.browsers.restart("s", true, &settings).await.unwrap();
        assert_eq!(hub.browser_status(Some("s"))["headless"], true);
        let r = hub.browsers.mcp(&hub, "s", &ticket, call("browser_get", json!({"what": "url"}))).await.unwrap();
        assert!(r["content"][0]["text"].as_str().unwrap().contains("restarted"), "{r}");
        drop(view);
        assert_eq!(hub.browser_status(Some("s"))["viewers"], 0);
        // Stopping closes the browser and deletes its profile
        let profile = hub.browsers.grants.lock().unwrap()["s"].slot.profile.clone();
        assert!(profile.exists());
        hub.browsers.change("s", "stop").unwrap();
        for _ in 0..50 {
            if !profile.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(!profile.exists(), "{}", profile.display());
        assert_eq!(hub.browser_status(Some("s"))["enabled"], false);
    }

    #[tokio::test]
    async fn container_slot_sharing_and_safe_stop() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_with_browser(home.path());
        let b = Browsers::new();
        let p1 = format!("owner-{}", uuid::Uuid::new_v4());
        let p2 = format!("other-{}", uuid::Uuid::new_v4());
        let side = format!("side-{}", uuid::Uuid::new_v4());
        let pid = format!("bp-{}", uuid::Uuid::new_v4().simple());

        b.configure_container(&p1, &pid, &settings).unwrap();
        // Idempotent for same owner & profile
        b.configure_container(&p1, &pid, &settings).unwrap();
        // Exclusive among owner sessions
        assert!(b.configure_container(&p2, &pid, &settings).unwrap_err().to_string().contains("another Chrome"));
        // Copilot / Ask AI side chat borrows the same Slot and keeps ticket/paused on idempotent re-config
        b.configure_shared(&side, &p1, &settings).unwrap();
        assert!(b.authorizes(&side, "mcp__yi_browser__browser_snapshot"));
        let first_ticket = b.grants.lock().unwrap()[&side].ticket.clone();
        b.change(&side, "pause").unwrap();
        b.configure_shared(&side, &p1, &settings).unwrap();
        assert_eq!(b.grants.lock().unwrap()[&side].ticket, first_ticket);
        assert!(b.grants.lock().unwrap()[&side].paused);
        b.change(&side, "resume").unwrap();
        {
            let grants = b.grants.lock().unwrap();
            assert!(Arc::ptr_eq(&grants[&p1].slot, &grants[&side].slot));
        }
        // Pausing owner pauses shared grant too
        b.change(&p1, "pause").unwrap();
        assert!(!b.authorizes(&side, "mcp__yi_browser__browser_snapshot"));
        b.change(&p1, "resume").unwrap();
        assert!(b.authorizes(&side, "mcp__yi_browser__browser_snapshot"));
        // Stopping shared grant does NOT close owner slot
        b.change(&side, "stop").unwrap();
        assert!(b.enabled(&p1));
        assert!(!b.grants.lock().unwrap()[&p1].slot.closed.load(Ordering::SeqCst));
        // Closing container slot tears down owner and any shared grants without deleting container dir
        b.configure_shared(&side, &p1, &settings).unwrap();
        std::fs::create_dir_all(container_dir(&pid)).unwrap();
        std::fs::write(container_dir(&pid).join("marker"), b"keep").unwrap();
        write_cookie_seed(
            &container_dir(&pid),
            &[BrowserCookie {
                name: "sid".into(),
                value: "v".into(),
                domain: "127.0.0.1".into(),
                path: "/".into(),
                expires: None,
                http_only: true,
                secure: false,
                same_site: Some("Lax".into()),
                partition_key: Some(json!({ "topLevelSite": "https://site.test" })),
            }],
        )
        .unwrap();
        assert!(container_dir(&pid).join(COOKIE_SEED_FILE).exists());
        b.session_clear_data(&p2, &pid, true, true).await.unwrap();
        assert!(!container_dir(&pid).join(COOKIE_SEED_FILE).exists());
        b.close_container_slot(&p1).await;
        assert!(!b.enabled(&p1) && !b.enabled(&side));
        assert!(container_dir(&pid).join("marker").exists());
        remove_container_dir(&pid);
    }

    #[test]
    fn shared_copilot_upload_roots_exclude_user_home() {
        isolate();
        let dl = container_downloads_dir("bp-upload-test");
        let shared_roots = Browsers::upload_roots_for_grant(true, "~", "side-1", &dl);
        assert_eq!(shared_roots.cwd.as_deref(), Some(dl.as_path()));
        assert!(!shared_roots.roots.contains(&crate::paths::expand("~")));
        assert!(shared_roots.roots.contains(&dl));
        assert!(shared_roots.roots.contains(&crate::paths::base_dir().join("uploads").join("side-1")));

        let owner_roots = Browsers::upload_roots_for_grant(false, "~", "owner-1", &dl);
        assert!(owner_roots.roots.contains(&crate::paths::expand("~")));
    }

    #[tokio::test]
    async fn session_downloads_list_delete_clear_and_safety() {
        isolate();
        let b = Browsers::new();
        let sid = format!("dl-test-{}", uuid::Uuid::new_v4());
        let pid = format!("bp-dl-{}", uuid::Uuid::new_v4().simple());
        let dir = container_downloads_dir(&pid);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("b.txt"), b"world!").unwrap();
        std::fs::write(dir.join("partial.crdownload"), b"skip").unwrap();

        let listed = b.session_downloads(&sid, Some(&pid), &json!({ "action": "list" })).await.unwrap();
        let items: Vec<BrowserDownload> = serde_json::from_value(listed["downloads"].clone()).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|d| d.state == "completed"));

        assert!(b.session_downloads(&sid, Some(&pid), &json!({ "action": "delete", "name": "../outside.txt" })).await.is_err());
        b.session_downloads(&sid, Some(&pid), &json!({ "action": "delete", "name": "a.txt" })).await.unwrap();
        assert!(!dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());

        b.session_downloads(&sid, Some(&pid), &json!({ "action": "clear" })).await.unwrap();
        assert!(!dir.join("b.txt").exists());
        assert!(dir.join("partial.crdownload").exists());
        remove_container_dir(&pid);
        assert!(!dir.exists());
    }
}
