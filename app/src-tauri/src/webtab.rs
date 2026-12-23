//! Web tabs of the file panel as native child webviews of the main window (Windows only for now).
//! An iframe can't show sites that forbid embedding and can't follow navigation in cross-origin pages;
//! a child webview is a real top-level page. The frontend keeps a placeholder element in the panel and
//! sends its rectangle (logical px) here; it hides the webview while a menu or dialog covers it, because
//! a native view always paints above the main webview.
//!
//! Whatever of the app lies on top of the view is cut out of the view's window region (`set_holes`), so the app's
//! element shows through and the rest of the page stays live; the frontend swaps the view for a capture
//! (`webtab_capture`) when something covers most of it.
//!
//! Safety: pages here are remote, so Tauri's ACL already rejects their IPC calls (`Webview::on_message`
//! checks every non-local origin). What we must prevent is the child landing on a local origin, where IPC
//! would be allowed: the app itself, its custom protocols (ahfs, ipc, asset) or anything that isn't http(s).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;
use crate::HubCallError;
use serde::{Deserialize, Serialize};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Rect, Url, WebviewBuilder, WebviewUrl};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2DownloadOperation;
use yi_client::ErrorDetail;

type WtResult<T> = Result<T, HubCallError>;

fn wt_err(key: &str, msg: impl Into<String>) -> HubCallError {
    HubCallError::coded(key, msg)
}

fn wt_err_detail(detail: ErrorDetail, msg: impl Into<String>) -> HubCallError {
    HubCallError::with_detail(detail, msg)
}

const PREFIX: &str = "webtab-";
const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

fn lock_or_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn catch_com<F: FnOnce() -> windows::core::Result<()>>(ctx: &'static str, f: F) -> windows::core::Result<()> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(_) => {
            crate::diagnostics::log_event("webtab.panic", ctx);
            Ok(())
        }
    }
}

fn catch_ui<F: FnOnce()>(ctx: &'static str, f: F) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
        crate::diagnostics::log_event("webtab.panic", ctx);
    }
}

/// Maps active child webview labels to their container profile id so cleanup and deletion know which views belong to a container.
static PROFILES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Labels created with an explicit isolated WebView2 data directory (never sharing the main window's profile).
static ISOLATED_LABELS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
/// Tracks explicit navigation requests against WebView2 `NavigationId` per webtab label.
static NAV_TRACKERS: LazyLock<Mutex<HashMap<String, NavTracker>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Active Design Mode nonces per webtab label (present only while inspection is toggled on).
static INSPECT_NONCES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Per-label desired vs applied WebView2 memory target state (converged strictly on the UI thread).
static MEM_TARGET_STATE: LazyLock<Mutex<HashMap<String, MemTargetState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_DL_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct MemTargetState {
    desired_low: bool,
    applied_low: bool,
    in_flight: bool,
}

fn request_mem_target(map: &mut HashMap<String, MemTargetState>, label: &str, low: bool) -> bool {
    let st = map.entry(label.to_string()).or_default();
    st.desired_low = low;
    if st.in_flight || st.applied_low == st.desired_low {
        return false;
    }
    st.in_flight = true;
    true
}

fn take_mem_target_on_ui(map: &mut HashMap<String, MemTargetState>, label: &str) -> Option<bool> {
    let st = map.get_mut(label)?;
    st.in_flight = false;
    if st.applied_low == st.desired_low {
        return None;
    }
    st.applied_low = st.desired_low;
    Some(st.applied_low)
}

fn clear_mem_target_in_flight(map: &mut HashMap<String, MemTargetState>, label: &str) {
    if let Some(st) = map.get_mut(label) {
        st.in_flight = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingExplicitNav {
    nav_seq: u64,
    target_url: String,
    nav_id: Option<u64>,
    committed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NavAction {
    Ignore,
    Emit {
        kind: &'static str,
        url: Option<String>,
        title: Option<String>,
        nav_seq: Option<u64>,
        nav_done: bool,
        ok: Option<bool>,
    },
}

fn urls_match(expected: &str, actual: &str) -> bool {
    if expected == actual {
        return true;
    }
    match (Url::parse(expected), Url::parse(actual)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[derive(Debug, Default)]
struct NavTracker {
    pending: Option<PendingExplicitNav>,
    active_nav_id: Option<u64>,
    seen_nav_ids: HashSet<u64>,
}

impl NavTracker {
    fn begin_explicit(&mut self, nav_seq: u64, target_url: String) {
        if nav_seq > 0 {
            self.pending = Some(PendingExplicitNav {
                nav_seq,
                target_url,
                nav_id: None,
                committed: false,
            });
        } else {
            self.pending = None;
        }
    }

    fn abort_explicit(&mut self, nav_seq: u64) {
        if self.pending.as_ref().is_some_and(|p| p.nav_seq == nav_seq) {
            self.pending = None;
        }
    }

    fn clear_explicit(&mut self) {
        self.pending = None;
    }

    fn record_nav_id(&mut self, nav_id: u64) -> bool {
        if self.seen_nav_ids.len() > 256 {
            let keep_active = self.active_nav_id;
            let keep_pending = self.pending.as_ref().and_then(|p| p.nav_id);
            self.seen_nav_ids.clear();
            if let Some(id) = keep_active {
                self.seen_nav_ids.insert(id);
            }
            if let Some(id) = keep_pending {
                self.seen_nav_ids.insert(id);
            }
        }
        !self.seen_nav_ids.insert(nav_id)
    }

    fn on_navigation_starting(&mut self, nav_id: u64, uri: &str, is_redirected: bool, is_allowed: bool) -> NavAction {
        if uri == "about:blank" {
            return NavAction::Ignore;
        }
        let was_seen = self.record_nav_id(nav_id);
        if !is_allowed {
            let matches_pending = self.pending.as_ref().is_some_and(|p| {
                p.nav_id == Some(nav_id)
                    || (p.nav_id.is_none() && !is_redirected && !was_seen && urls_match(&p.target_url, uri))
            });
            if matches_pending {
                let seq = self.pending.take().map(|p| p.nav_seq);
                return NavAction::Emit {
                    kind: "blocked",
                    url: (!uri.is_empty()).then(|| uri.to_string()),
                    title: None,
                    nav_seq: seq,
                    nav_done: true,
                    ok: Some(false),
                };
            }
            if self.pending.is_some() {
                return NavAction::Ignore;
            }
            return NavAction::Emit {
                kind: "blocked",
                url: (!uri.is_empty()).then(|| uri.to_string()),
                title: None,
                nav_seq: None,
                nav_done: false,
                ok: Some(false),
            };
        }

        let mut supersede = None;
        if let Some(p) = self.pending.as_mut() {
            if p.nav_id == Some(nav_id) {
                self.active_nav_id = Some(nav_id);
                return NavAction::Emit {
                    kind: "loading",
                    url: Some(uri.to_string()),
                    title: None,
                    nav_seq: Some(p.nav_seq),
                    nav_done: false,
                    ok: None,
                };
            }
            if let Some(bound_id) = p.nav_id {
                if !is_redirected && !was_seen && nav_id > bound_id {
                    if p.committed {
                        // Allow client-side redirects initiated after the explicit navigation already committed
                        p.nav_id = Some(nav_id);
                        p.committed = false;
                        self.active_nav_id = Some(nav_id);
                        return NavAction::Emit {
                            kind: "loading",
                            url: Some(uri.to_string()),
                            title: None,
                            nav_seq: Some(p.nav_seq),
                            nav_done: false,
                            ok: None,
                        };
                    }
                    supersede = Some(p.nav_seq);
                } else {
                    return NavAction::Ignore;
                }
            } else if !is_redirected && !was_seen && urls_match(&p.target_url, uri) {
                p.nav_id = Some(nav_id);
                self.active_nav_id = Some(nav_id);
                return NavAction::Emit {
                    kind: "loading",
                    url: Some(uri.to_string()),
                    title: None,
                    nav_seq: Some(p.nav_seq),
                    nav_done: false,
                    ok: None,
                };
            } else {
                return NavAction::Ignore;
            }
        }
        if let Some(superseded_seq) = supersede {
            self.pending = None;
            self.active_nav_id = Some(nav_id);
            return NavAction::Emit {
                kind: "loading",
                url: Some(uri.to_string()),
                title: None,
                nav_seq: Some(superseded_seq),
                nav_done: true,
                ok: None,
            };
        }

        self.active_nav_id = Some(nav_id);
        NavAction::Emit {
            kind: "loading",
            url: Some(uri.to_string()),
            title: None,
            nav_seq: None,
            nav_done: false,
            ok: None,
        }
    }

    fn on_source_changed(&mut self, is_new_document: bool, current_url: Option<&str>) -> NavAction {
        if is_new_document {
            return NavAction::Ignore;
        }
        let Some(clean_url) = current_url
            .filter(|u| !u.is_empty() && *u != "about:blank")
            .map(str::to_string)
        else {
            return NavAction::Ignore;
        };
        let matches_pending = self
            .pending
            .as_ref()
            .is_some_and(|p| p.nav_id.is_none() && urls_match(&p.target_url, &clean_url));
        if !matches_pending {
            return NavAction::Ignore;
        }
        let seq = self.pending.take().map(|p| p.nav_seq);
        NavAction::Emit {
            kind: "loaded",
            url: Some(clean_url),
            title: None,
            nav_seq: seq,
            nav_done: true,
            ok: Some(true),
        }
    }

    fn on_content_loading(&mut self, nav_id: u64) {
        if let Some(p) = self.pending.as_mut() {
            if p.nav_id == Some(nav_id) {
                p.committed = true;
            }
        }
    }

    fn on_navigation_completed(&mut self, nav_id: u64, current_url: Option<&str>, is_success: bool) -> NavAction {
        let clean_url = current_url
            .filter(|u| !u.is_empty() && *u != "about:blank")
            .map(str::to_string);
        if let Some(p) = self.pending.as_ref() {
            if p.nav_id != Some(nav_id) {
                return NavAction::Ignore;
            }
            let seq = p.nav_seq;
            let committed = p.committed;
            self.pending = None;
            let emit_url = if is_success || committed { clean_url } else { None };
            return NavAction::Emit {
                kind: "loaded",
                url: emit_url,
                title: None,
                nav_seq: Some(seq),
                nav_done: true,
                ok: Some(is_success),
            };
        }
        if self.active_nav_id.is_some() && self.active_nav_id != Some(nav_id) {
            return NavAction::Ignore;
        }
        if clean_url.is_none() {
            if self.active_nav_id == Some(nav_id) {
                return NavAction::Emit {
                    kind: "loaded",
                    url: None,
                    title: None,
                    nav_seq: None,
                    nav_done: false,
                    ok: Some(is_success),
                };
            }
            return NavAction::Ignore;
        }
        NavAction::Emit {
            kind: "loaded",
            url: clean_url,
            title: None,
            nav_seq: None,
            nav_done: false,
            ok: Some(is_success),
        }
    }

    fn on_title_changed(&self, current_url: Option<&str>, title: String) -> NavAction {
        let clean_url = current_url.filter(|u| !u.is_empty()).map(str::to_string);
        if clean_url.as_deref() == Some("about:blank") {
            return NavAction::Ignore;
        }
        if let Some(p) = self.pending.as_ref() {
            if !p.committed {
                return NavAction::Ignore;
            }
            return NavAction::Emit {
                kind: "title",
                url: clean_url,
                title: Some(title),
                nav_seq: Some(p.nav_seq),
                nav_done: false,
                ok: None,
            };
        }
        NavAction::Emit {
            kind: "title",
            url: clean_url,
            title: Some(title),
            nav_seq: None,
            nav_done: false,
            ok: None,
        }
    }

    fn on_process_failed(&mut self, msg: String) -> NavAction {
        let seq = self.pending.take().map(|p| p.nav_seq);
        self.active_nav_id = None;
        NavAction::Emit {
            kind: "error",
            url: None,
            title: Some(msg),
            nav_seq: seq,
            nav_done: true,
            ok: Some(false),
        }
    }
}

fn nav_begin_explicit(label: &str, nav_seq: u64, target_url: &str) {
    lock_or_recover(&NAV_TRACKERS)
        .entry(label.to_string())
        .or_default()
        .begin_explicit(nav_seq, target_url.to_string());
}

fn nav_abort_explicit(label: &str, nav_seq: u64) {
    if let Some(t) = lock_or_recover(&NAV_TRACKERS).get_mut(label) {
        t.abort_explicit(nav_seq);
    }
}

fn nav_clear_explicit(label: &str) {
    if let Some(t) = lock_or_recover(&NAV_TRACKERS).get_mut(label) {
        t.clear_explicit();
    }
}

#[derive(Clone)]
struct ActiveDownload {
    label: String,
    url: String,
    path: String,
    name: String,
    op: ICoreWebView2DownloadOperation,
}

thread_local! {
    /// Active WebView2 download operations (UI thread only).
    static ACTIVE_DOWNLOADS: RefCell<HashMap<String, ActiveDownload>> = RefCell::new(HashMap::new());
}

unsafe fn reconcile_downloads_for_label(app: &AppHandle, label: &str, force_cancel: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED, COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED,
        COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS,
    };

    let targets: Vec<(String, ActiveDownload)> = ACTIVE_DOWNLOADS.with(|map| {
        map.try_borrow()
            .map(|g| {
                g.iter()
                    .filter(|(_, item)| item.label == label)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default()
    });
    for (dl_id, entry) in targets {
        if force_cancel {
            let _ = entry.op.Cancel();
        }
        let mut state = COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
        let state_err = entry.op.State(&mut state).is_err();
        if force_cancel || state_err || state != COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
            ACTIVE_DOWNLOADS.with(|map| {
                if let Ok(mut g) = map.try_borrow_mut() {
                    g.remove(&dl_id);
                }
            });
            let ok = !force_cancel && !state_err && state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED;
            let mut reason = Default::default();
            let canceled = force_cancel
                || state_err
                || (!ok
                    && entry.op.InterruptReason(&mut reason).is_ok()
                    && reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED);
            let mut recv_i64 = 0i64;
            let recv = entry.op.BytesReceived(&mut recv_i64).ok().filter(|_| recv_i64 >= 0).map(|_| recv_i64 as u64);
            let size = if ok && !entry.path.is_empty() {
                std::fs::metadata(&entry.path).ok().map(|m| m.len()).or(recv)
            } else {
                recv
            };
            let mut tot_i64 = 0i64;
            let tot = entry
                .op
                .TotalBytesToReceive(&mut tot_i64)
                .ok()
                .filter(|_| tot_i64 > 0)
                .map(|_| tot_i64 as u64)
                .or(size);
            emit_download(
                app,
                &entry.label,
                "downloadDone",
                Some(dl_id),
                (!entry.url.is_empty()).then_some(entry.url),
                (!entry.path.is_empty()).then_some(entry.path),
                (!entry.name.is_empty()).then_some(entry.name),
                size,
                recv.or(size),
                tot,
                Some(ok),
                canceled.then_some(true),
            );
        }
    }
}

pub fn is_safe_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn default_webtab_dir(app: &AppHandle) -> WtResult<PathBuf> {
    Ok(app.path().app_data_dir().map_err(|e| e.to_string())?.join("web-tabs-profile"))
}

fn can_clear_webtab_label(isolated: bool) -> WtResult<()> {
    if !isolated {
        return Err(wt_err(
            "webtab.cannotClearDefaultProfile",
            "Refusing to clear the default profile shared with the main app window",
        ));
    }
    Ok(())
}

fn profile_dir(app: &AppHandle, profile_id: &str) -> WtResult<PathBuf> {
    if !is_safe_profile_id(profile_id) {
        return Err(wt_err("browser.invalidProfileId", "Invalid container ID"));
    }
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("web-profiles")
        .join(profile_id))
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else { return 0 };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_file() {
            total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
        } else if ft.is_dir() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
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
            | "lockfile"
            | "LOCK"
    ) || name.starts_with("Singleton")
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    let rd = std::fs::read_dir(src).map_err(|e| e.to_string())?;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_clone_entry(&name_str) {
            continue;
        }
        let s = entry.path();
        let d = dst.join(&name);
        if ft.is_dir() {
            let _ = copy_dir_filtered(&s, &d);
        } else if ft.is_file() {
            let _ = std::fs::copy(&s, &d);
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<f64>,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq)]
struct NormalizedWin32Cookie {
    name: String,
    value: String,
    /// Raw WebView2 domain: leading `.` indicates a domain-scoped cookie (matches subdomains);
    /// no leading `.` indicates a host-only cookie.
    domain: String,
    path: String,
    expires: Option<f64>,
    http_only: bool,
    secure: bool,
    same_site: Option<&'static str>,
}

fn normalize_same_site_str(s: Option<&str>) -> Option<&'static str> {
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("strict") => Some("Strict"),
        Some("lax") => Some("Lax"),
        Some("none") => Some("None"),
        _ => None,
    }
}

fn normalize_native_cookie_for_write(
    c: &NativeCookie,
    fallback_url: Option<&str>,
) -> WtResult<NormalizedWin32Cookie> {
    if c.partition_key.is_some() {
        return Err(wt_err(
            "webtab.partitionedCookieUnsupported",
            "WebView2 does not yet support writing partitioned cookies",
        ));
    }
    let name = c.name.trim();
    if name.is_empty() {
        return Err(wt_err("webtab.cookieNameEmpty", "Cookie name cannot be empty"));
    }
    let is_host_prefix = name.starts_with("__Host-");
    let is_secure_prefix = name.starts_with("__Secure-");
    let raw_domain = {
        let d = c.domain.trim();
        if !d.is_empty() {
            d.to_string()
        } else if let Some(host) = fallback_url
            .and_then(|u| Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_string))
        {
            host
        } else {
            return Err(wt_err_detail(
                ErrorDetail::new("webtab.cookieMissingDomain").param("name", c.name.clone()),
                format!("Cookie {} is missing a domain or valid URL", c.name),
            ));
        }
    };
    let domain = if is_host_prefix {
        let bare = raw_domain.trim_start_matches('.');
        if bare.is_empty() {
            return Err(wt_err_detail(
                ErrorDetail::new("webtab.cookieMissingDomain").param("name", c.name.clone()),
                format!("Cookie {} is missing a domain or valid URL", c.name),
            ));
        }
        bare.to_string()
    } else {
        raw_domain
    };
    let path = if is_host_prefix {
        "/".to_string()
    } else if c.path.trim().is_empty() {
        "/".to_string()
    } else {
        c.path.trim().to_string()
    };
    let same_site = normalize_same_site_str(c.same_site.as_deref());
    // WebView2 requires Secure when SameSite=None, and __Host- / __Secure- prefixes also require Secure.
    let secure = c.secure || same_site == Some("None") || is_host_prefix || is_secure_prefix;
    let expires = c.expires.filter(|t| t.is_finite() && *t > 0.0);
    Ok(NormalizedWin32Cookie {
        name: name.to_string(),
        value: c.value.clone(),
        domain,
        path,
        expires,
        http_only: c.http_only,
        secure,
        same_site,
    })
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileCookiesState {
    pub mtime_ms: u64,
    pub has_live_webview: bool,
}

fn profile_cookies_mtime_in_dir(dir: &Path) -> u64 {
    let mut max_ms = 0u64;
    for rel in [
        "EBWebView/Default/Network/Cookies",
        "EBWebView/Default/Network/Cookies-wal",
        "EBWebView/Default/Network/Cookies-journal",
        "EBWebView/Default/Cookies",
        "EBWebView/Default/Cookies-journal",
    ] {
        if let Ok(md) = std::fs::metadata(dir.join(rel)) {
            if let Ok(mod_t) = md.modified() {
                if let Ok(dur) = mod_t.duration_since(std::time::UNIX_EPOCH) {
                    max_ms = max_ms.max(dur.as_millis() as u64);
                }
            }
        }
    }
    max_ms
}

#[derive(Deserialize)]
pub struct Bounds {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    r: f64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Ev {
    label: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    download_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    received_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    canceled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    zoom: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nav_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nav_done: Option<bool>,
}

fn emit(app: &AppHandle, label: &str, kind: &'static str, url: Option<String>, title: Option<String>) {
    let _ = app.emit_to("main", "webtab", Ev {
        label: label.to_string(),
        kind,
        url,
        title,
        download_id: None,
        path: None,
        name: None,
        size: None,
        received_bytes: None,
        total_bytes: None,
        ok: None,
        canceled: None,
        zoom: None,
        nav_seq: None,
        nav_done: None,
    });
}

fn emit_nav_action(app: &AppHandle, label: &str, action: NavAction) {
    let NavAction::Emit {
        kind,
        url,
        title,
        nav_seq,
        nav_done,
        ok,
    } = action
    else {
        return;
    };
    let _ = app.emit_to("main", "webtab", Ev {
        label: label.to_string(),
        kind,
        url,
        title,
        download_id: None,
        path: None,
        name: None,
        size: None,
        received_bytes: None,
        total_bytes: None,
        ok,
        canceled: None,
        zoom: None,
        nav_seq,
        nav_done: nav_done.then_some(true),
    });
}

fn emit_zoom(app: &AppHandle, label: &str, zoom: f64) {
    let _ = app.emit_to("main", "webtab", Ev {
        label: label.to_string(),
        kind: "zoom",
        url: None,
        title: None,
        download_id: None,
        path: None,
        name: None,
        size: None,
        received_bytes: None,
        total_bytes: None,
        ok: None,
        canceled: None,
        zoom: Some(zoom),
        nav_seq: None,
        nav_done: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_download(
    app: &AppHandle,
    label: &str,
    kind: &'static str,
    download_id: Option<String>,
    url: Option<String>,
    path: Option<String>,
    name: Option<String>,
    size: Option<u64>,
    received_bytes: Option<u64>,
    total_bytes: Option<u64>,
    ok: Option<bool>,
    canceled: Option<bool>,
) {
    let _ = app.emit_to("main", "webtab", Ev {
        label: label.to_string(),
        kind,
        url,
        title: None,
        download_id,
        path,
        name,
        size,
        received_bytes,
        total_bytes,
        ok,
        canceled,
        zoom: None,
        nav_seq: None,
        nav_done: None,
    });
}

fn check_label(l: &str) -> WtResult<()> {
    let id = l.strip_prefix(PREFIX).ok_or_else(|| wt_err("webtab.invalidLabel", "Invalid tab label"))?;
    if id.is_empty() || id.len() > 40 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(wt_err("webtab.invalidLabel", "Invalid tab label"));
    }
    Ok(())
}

/// Origin of the app's own pages (tauri://localhost, http://tauri.localhost or the dev server)
fn app_origin(app: &AppHandle) -> Option<String> {
    app.get_webview("main").and_then(|w| w.url().ok()).map(|u| u.origin().ascii_serialization())
}

/// Hosts Tauri uses for custom protocols on Windows (`http://<scheme>.localhost`)
const INTERNAL_HOSTS: [&str; 4] = ["tauri.localhost", "ipc.localhost", "ahfs.localhost", "asset.localhost"];

fn allowed(app_origin: Option<&str>, u: &Url) -> bool {
    if u.scheme() == "about" {
        return u.as_str() == "about:blank";
    }
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if INTERNAL_HOSTS.contains(&host.as_str()) {
        return false;
    }
    app_origin != Some(u.origin().ascii_serialization().as_str())
}

fn parse(app: &AppHandle, url: &str) -> WtResult<Url> {
    let u = Url::parse(url).map_err(|_| wt_err("webtab.invalidUrl", "Invalid URL"))?;
    if !matches!(u.scheme(), "http" | "https") || !allowed(app_origin(app).as_deref(), &u) {
        return Err(wt_err("webtab.urlNotAllowed", "This URL cannot be opened here"));
    }
    Ok(u)
}

fn rect(b: &Bounds) -> Rect {
    Rect {
        position: LogicalPosition::new(b.x, b.y).into(),
        size: LogicalSize::new(b.w.max(1.0), b.h.max(1.0)).into(),
    }
}

fn should_reload_current_url(current_url: Option<&Url>) -> bool {
    current_url.is_some_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// Create the child webview (async: building a webview from a sync command deadlocks on Windows)
#[tauri::command]
pub async fn webtab_open(
    app: AppHandle,
    label: String,
    url: String,
    bounds: Bounds,
    profile_id: Option<String>,
    nav_seq: Option<u64>,
    cookies: Option<Vec<NativeCookie>>,
) -> WtResult<serde_json::Value> {
    check_label(&label)?;
    let u = parse(&app, &url)?;
    let seq_opt = nav_seq.filter(|&s| s > 0);
    let clean_pid = profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(w) = app.get_webview(&label) {
        let (mut imported, mut skipped) = (0usize, 0usize);
        if let Some(list) = cookies.filter(|c| !c.is_empty()) {
            (imported, skipped) = import_cookies_into_webview(w.clone(), list).await?;
        }
        if let Some(seq) = seq_opt {
            nav_begin_explicit(&label, seq, u.as_str());
        } else {
            nav_clear_explicit(&label);
        }
        let nav_res = if u.fragment().is_some() && w.url().ok().as_ref() == Some(&u) {
            w.reload()
        } else {
            w.navigate(u)
        };
        if let Err(e) = nav_res {
            if let Some(seq) = seq_opt {
                nav_abort_explicit(&label, seq);
            }
            return Err(e.to_string().into());
        }
        w.set_bounds(rect(&bounds)).map_err(|e| e.to_string())?;
        return Ok(serde_json::json!({ "imported": imported, "skipped": skipped }));
    }
    let window = app.get_window("main").ok_or_else(|| wt_err("webtab.mainWindowNotFound", "Main window not found"))?;
    let origin = app_origin(&app);
    let (a2, l2) = (app.clone(), label.clone());
    let data_dir = match clean_pid.as_deref() {
        Some(pid) => profile_dir(&app, pid)?,
        None => default_webtab_dir(&app)?,
    };
    std::fs::create_dir_all(&data_dir).map_err(|e| {
        wt_err_detail(
            ErrorDetail::new("webtab.createDataDirFailed").param("cause", e.to_string()),
            format!("Failed to create web data directory: {e}"),
        )
    })?;
    let blank = Url::parse("about:blank").map_err(|e| e.to_string())?;
    let builder = WebviewBuilder::new(&label, WebviewUrl::External(blank))
        .zoom_hotkeys_enabled(true)
        .data_directory(data_dir)
        // Links with target=_blank and window.open become new tabs in the panel
        .on_new_window(move |u, _| {
            emit(&a2, &l2, "newWindow", Some(u.to_string()), None);
            NewWindowResponse::Deny
        });
    let webview = window
        .add_child(builder, LogicalPosition::new(bounds.x, bounds.y), LogicalSize::new(bounds.w.max(1.0), bounds.h.max(1.0)))
        .map_err(|e| {
            wt_err_detail(
                ErrorDetail::new("webtab.openFailed").param("cause", e.to_string()),
                format!("Failed to open web page: {e}"),
            )
        })?;
    lock_or_recover(&ISOLATED_LABELS).insert(label.clone());
    if let Some(pid) = clean_pid {
        lock_or_recover(&PROFILES).insert(label.clone(), pid);
    }
    lock_or_recover(&NAV_TRACKERS).entry(label.clone()).or_default();
    let app_z = app.clone();
    let label_z = label.clone();
    let (reg_tx, reg_rx) = tokio::sync::oneshot::channel::<WtResult<()>>();
    let reg_slot = std::sync::Arc::new(Mutex::new(Some(reg_tx)));
    let reg_done = reg_slot.clone();
    let hook_res = webview.with_webview(move |pw| {
        catch_ui("webtab_open.with_webview", move || unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_4, COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED, COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED,
            COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS,
        };
        use webview2_com::{
            take_pwstr, BytesReceivedChangedEventHandler, ContentLoadingEventHandler,
            DocumentTitleChangedEventHandler, DownloadStartingEventHandler, NavigationCompletedEventHandler,
            NavigationStartingEventHandler, ProcessFailedEventHandler, SourceChangedEventHandler,
            StateChangedEventHandler, WebMessageReceivedEventHandler,
        };
        use windows::core::{Interface, PWSTR};

        let mut nav_reg_res: WtResult<()> = Ok(());
        match pw.controller().CoreWebView2() {
            Ok(core) => {
                if let Ok(settings) = core.Settings() {
                    let _ = settings.SetAreDevToolsEnabled(true);
                }

                let app_wm = app_z.clone();
                let label_wm = label_z.clone();
                let mut wm_token = 0i64;
                let _ = core.add_WebMessageReceived(
                    &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                        catch_com("webtab.WebMessageReceived", || {
                            let Some(args) = args else { return Ok(()); };
                            let mut raw_pwstr = PWSTR::null();
                            let raw = if args.TryGetWebMessageAsString(&mut raw_pwstr).is_ok() {
                                take_pwstr(raw_pwstr)
                            } else {
                                return Ok(());
                            };
                            let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                                return Ok(());
                            };
                            let Some(nonce) = val.get("__yiInspectNonce").and_then(|v| v.as_str()) else {
                                return Ok(());
                            };
                            let valid = {
                                let map = lock_or_recover(&INSPECT_NONCES);
                                map.get(&label_wm).is_some_and(|n| n == nonce)
                            };
                            if !valid {
                                return Ok(());
                            }
                            if val.get("kind").and_then(|v| v.as_str()) == Some("cancel") {
                                lock_or_recover(&INSPECT_NONCES).remove(&label_wm);
                                let _ = app_wm.emit_to("main", "webtab-inspect-cancelled", serde_json::json!({ "label": label_wm }));
                                return Ok(());
                            }
                            if let Some(payload) = val.get("picked") {
                                let mut out = payload.clone();
                                if let Some(obj) = out.as_object_mut() {
                                    obj.insert("label".into(), serde_json::json!(label_wm));
                                }
                                let _ = app_wm.emit_to("main", "webtab-inspect-picked", out);
                            }
                            Ok(())
                        })
                    })),
                    &mut wm_token,
                );

                let app_pf = app_z.clone();
                let label_pf = label_z.clone();
                let mut pf_token = 0i64;
                let _ = core.add_ProcessFailed(
                    &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                        catch_com("webtab.ProcessFailed", || {
                            let Some(info) = args.as_ref().map(crate::diagnostics::describe_process_failed) else {
                                crate::diagnostics::log_event(
                                    "webview2.processFailed",
                                    &format!("label={label_pf} args=none"),
                                );
                                return Ok(());
                            };
                            crate::diagnostics::log_event(
                                "webview2.processFailed",
                                &format!("label={} {} fatal={}", label_pf, info.desc, info.is_main_page_fatal),
                            );
                            if info.is_main_page_fatal {
                                let action = {
                                    let mut map = lock_or_recover(&NAV_TRACKERS);
                                    map.entry(label_pf.clone())
                                        .or_default()
                                        .on_process_failed(format!("WebView2 process failed ({})", info.desc))
                                };
                                emit_nav_action(&app_pf, &label_pf, action);
                            }
                            Ok(())
                        })
                    })),
                    &mut pf_token,
                );

                let app_start = app_z.clone();
                let label_start = label_z.clone();
                let origin_start = origin.clone();
                let mut start_token = 0i64;
                if let Err(e) = core.add_NavigationStarting(
                    &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                        catch_com("webtab.NavigationStarting", || {
                            let Some(args) = args else {
                                return Ok(());
                            };
                            let mut nav_id = 0u64;
                            let _ = args.NavigationId(&mut nav_id);
                            let mut u_pwstr = PWSTR::null();
                            let uri = if args.Uri(&mut u_pwstr).is_ok() {
                                take_pwstr(u_pwstr)
                            } else {
                                String::new()
                            };
                            let mut redir = Default::default();
                            let is_redirected = args.IsRedirected(&mut redir).is_ok() && redir.as_bool();
                            let is_allowed = Url::parse(&uri).is_ok_and(|parsed| allowed(origin_start.as_deref(), &parsed));
                            if !is_allowed {
                                let _ = args.SetCancel(true);
                            } else if lock_or_recover(&INSPECT_NONCES).remove(&label_start).is_some() {
                                let _ = app_start.emit_to(
                                    "main",
                                    "webtab-inspect-cancelled",
                                    serde_json::json!({ "label": label_start }),
                                );
                            }
                            let action = {
                                let mut map = lock_or_recover(&NAV_TRACKERS);
                                map.entry(label_start.clone())
                                    .or_default()
                                    .on_navigation_starting(nav_id, &uri, is_redirected, is_allowed)
                            };
                            emit_nav_action(&app_start, &label_start, action);
                            Ok(())
                        })
                    })),
                    &mut start_token,
                ) {
                    nav_reg_res = Err(wt_err_detail(
                        ErrorDetail::new("webtab.navHookFailed").param("cause", e.to_string()),
                        format!("Failed to register native navigation handler: {e}"),
                    ));
                }

                let label_commit = label_z.clone();
                let mut commit_token = 0i64;
                let _ = core.add_ContentLoading(
                    &ContentLoadingEventHandler::create(Box::new(move |_, args| {
                        catch_com("webtab.ContentLoading", || {
                            if let Some(args) = args {
                                let mut nav_id = 0u64;
                                if args.NavigationId(&mut nav_id).is_ok() {
                                    let mut map = lock_or_recover(&NAV_TRACKERS);
                                    map.entry(label_commit.clone())
                                        .or_default()
                                        .on_content_loading(nav_id);
                                }
                            }
                            Ok(())
                        })
                    })),
                    &mut commit_token,
                );

                let app_comp = app_z.clone();
                let label_comp = label_z.clone();
                let mut comp_token = 0i64;
                let _ = core.add_NavigationCompleted(
                    &NavigationCompletedEventHandler::create(Box::new(move |core_opt, args| {
                        catch_com("webtab.NavigationCompleted", || {
                            let Some(args) = args else {
                                return Ok(());
                            };
                            let mut nav_id = 0u64;
                            let _ = args.NavigationId(&mut nav_id);
                            let mut success = Default::default();
                            let is_success = args.IsSuccess(&mut success).is_ok() && success.as_bool();
                            let current_url = core_opt.and_then(|c| {
                                let mut s_pwstr = PWSTR::null();
                                c.Source(&mut s_pwstr).ok().map(|_| take_pwstr(s_pwstr)).filter(|s| !s.is_empty())
                            });
                            let action = {
                                let mut map = lock_or_recover(&NAV_TRACKERS);
                                map.entry(label_comp.clone())
                                    .or_default()
                                    .on_navigation_completed(nav_id, current_url.as_deref(), is_success)
                            };
                            emit_nav_action(&app_comp, &label_comp, action);
                            Ok(())
                        })
                    })),
                    &mut comp_token,
                );

                // Also the only signal for SPA route changes (pushState fires no NavigationCompleted)
                let app_title = app_z.clone();
                let label_title = label_z.clone();
                let mut title_token = 0i64;
                let _ = core.add_DocumentTitleChanged(
                    &DocumentTitleChangedEventHandler::create(Box::new(move |core_opt, _| {
                        catch_com("webtab.DocumentTitleChanged", || {
                            let Some(c) = core_opt else {
                                return Ok(());
                            };
                            let current_url = {
                                let mut s_pwstr = PWSTR::null();
                                c.Source(&mut s_pwstr).ok().map(|_| take_pwstr(s_pwstr)).filter(|s| !s.is_empty())
                            };
                            let title = {
                                let mut t_pwstr = PWSTR::null();
                                if c.DocumentTitle(&mut t_pwstr).is_ok() {
                                    take_pwstr(t_pwstr)
                                } else {
                                    String::new()
                                }
                            };
                            let action = {
                                let mut map = lock_or_recover(&NAV_TRACKERS);
                                map.entry(label_title.clone())
                                    .or_default()
                                    .on_title_changed(current_url.as_deref(), title)
                            };
                            emit_nav_action(&app_title, &label_title, action);
                            Ok(())
                        })
                    })),
                    &mut title_token,
                );

                // Same-document navigations (e.g. #a -> #b) never fire NavigationStarting/Completed
                let app_src = app_z.clone();
                let label_src = label_z.clone();
                let mut src_token = 0i64;
                let _ = core.add_SourceChanged(
                    &SourceChangedEventHandler::create(Box::new(move |core_opt, args| {
                        catch_com("webtab.SourceChanged", || {
                            let Some(args) = args else {
                                return Ok(());
                            };
                            let mut new_doc = Default::default();
                            let is_new_document = args.IsNewDocument(&mut new_doc).is_ok() && new_doc.as_bool();
                            let current_url = core_opt.and_then(|c| {
                                let mut s_pwstr = PWSTR::null();
                                c.Source(&mut s_pwstr).ok().map(|_| take_pwstr(s_pwstr)).filter(|s| !s.is_empty())
                            });
                            let action = {
                                let mut map = lock_or_recover(&NAV_TRACKERS);
                                map.entry(label_src.clone())
                                    .or_default()
                                    .on_source_changed(is_new_document, current_url.as_deref())
                            };
                            emit_nav_action(&app_src, &label_src, action);
                            Ok(())
                        })
                    })),
                    &mut src_token,
                );

                if let Ok(core4) = core.cast::<ICoreWebView2_4>() {
                let app_dl = app_z.clone();
                let label_dl = label_z.clone();
                let mut dl_token = 0i64;
                let dl_handler = DownloadStartingEventHandler::create(Box::new(move |_, args| {
                    catch_com("webtab.DownloadStarting", || {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let _ = args.SetHandled(true);
                    let op = args.DownloadOperation()?;
                    let mut p_pwstr = PWSTR::null();
                    let path_str = if args.ResultFilePath(&mut p_pwstr).is_ok() {
                        take_pwstr(p_pwstr)
                    } else if op.ResultFilePath(&mut p_pwstr).is_ok() {
                        take_pwstr(p_pwstr)
                    } else {
                        String::new()
                    };
                    let mut u_pwstr = PWSTR::null();
                    let url_str = if op.Uri(&mut u_pwstr).is_ok() {
                        take_pwstr(u_pwstr)
                    } else {
                        String::new()
                    };
                    let mut total_i64 = 0i64;
                    let total_bytes = if op.TotalBytesToReceive(&mut total_i64).is_ok() && total_i64 > 0 {
                        Some(total_i64 as u64)
                    } else {
                        None
                    };
                    let dl_id = format!("ndl-{}", NEXT_DL_ID.fetch_add(1, Ordering::Relaxed));
                    let name = Path::new(&path_str)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "download".to_string());
                    ACTIVE_DOWNLOADS.with(|map| {
                        if let Ok(mut g) = map.try_borrow_mut() {
                            g.insert(
                                dl_id.clone(),
                                ActiveDownload {
                                    label: label_dl.clone(),
                                    url: url_str.clone(),
                                    path: path_str.clone(),
                                    name: name.clone(),
                                    op: op.clone(),
                                },
                            );
                        }
                    });
                    emit_download(
                        &app_dl,
                        &label_dl,
                        "downloadStart",
                        Some(dl_id.clone()),
                        (!url_str.is_empty()).then_some(url_str),
                        (!path_str.is_empty()).then_some(path_str),
                        Some(name),
                        None,
                        Some(0),
                        total_bytes,
                        None,
                        None,
                    );

                    let app_prog = app_dl.clone();
                    let label_prog = label_dl.clone();
                    let dl_id_prog = dl_id.clone();
                    let last_tick = Cell::new(None::<Instant>);
                    let mut prog_token = 0i64;
                    let _ = op.add_BytesReceivedChanged(
                        &BytesReceivedChangedEventHandler::create(Box::new(move |op_opt, _| {
                            catch_com("webtab.BytesReceivedChanged", || {
                                let Some(op) = op_opt else {
                                    return Ok(());
                                };
                                if let Some(prev) = last_tick.get() {
                                    if prev.elapsed().as_millis() < 120 {
                                        return Ok(());
                                    }
                                }
                                last_tick.set(Some(Instant::now()));
                                let mut recv_i64 = 0i64;
                                let recv = op.BytesReceived(&mut recv_i64).ok().filter(|_| recv_i64 >= 0).map(|_| recv_i64 as u64);
                                let mut tot_i64 = 0i64;
                                let tot = op.TotalBytesToReceive(&mut tot_i64).ok().filter(|_| tot_i64 > 0).map(|_| tot_i64 as u64);
                                emit_download(
                                    &app_prog,
                                    &label_prog,
                                    "downloadProgress",
                                    Some(dl_id_prog.clone()),
                                    None,
                                    None,
                                    None,
                                    None,
                                    recv,
                                    tot,
                                    None,
                                    None,
                                );
                                Ok(())
                            })
                        })),
                        &mut prog_token,
                    );

                    let app_done = app_dl.clone();
                    let label_done = label_dl.clone();
                    let dl_id_done = dl_id;
                    let mut state_token = 0i64;
                    let _ = op.add_StateChanged(
                        &StateChangedEventHandler::create(Box::new(move |op_opt, _| {
                            catch_com("webtab.StateChanged", || {
                                let Some(op) = op_opt else {
                                    return Ok(());
                                };
                                let mut state = COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
                                if op.State(&mut state).is_err() || state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
                                    return Ok(());
                                }
                                ACTIVE_DOWNLOADS.with(|map| {
                                    if let Ok(mut g) = map.try_borrow_mut() {
                                        g.remove(&dl_id_done);
                                    }
                                });
                                let ok = state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED;
                                let mut reason = Default::default();
                                let canceled = !ok
                                    && op.InterruptReason(&mut reason).is_ok()
                                    && reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED;
                                let mut p_pwstr = PWSTR::null();
                                let path_str = if op.ResultFilePath(&mut p_pwstr).is_ok() {
                                    take_pwstr(p_pwstr)
                                } else {
                                    String::new()
                                };
                                let mut u_pwstr = PWSTR::null();
                                let url_str = if op.Uri(&mut u_pwstr).is_ok() {
                                    take_pwstr(u_pwstr)
                                } else {
                                    String::new()
                                };
                                let name = Path::new(&path_str)
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .filter(|s| !s.is_empty());
                                let mut recv_i64 = 0i64;
                                let recv = op.BytesReceived(&mut recv_i64).ok().filter(|_| recv_i64 >= 0).map(|_| recv_i64 as u64);
                                let size = if ok && !path_str.is_empty() {
                                    std::fs::metadata(&path_str).ok().map(|m| m.len()).or(recv)
                                } else {
                                    recv
                                };
                                let mut tot_i64 = 0i64;
                                let tot = op.TotalBytesToReceive(&mut tot_i64).ok().filter(|_| tot_i64 > 0).map(|_| tot_i64 as u64).or(size);
                                emit_download(
                                    &app_done,
                                    &label_done,
                                    "downloadDone",
                                    Some(dl_id_done.clone()),
                                    (!url_str.is_empty()).then_some(url_str),
                                    (!path_str.is_empty()).then_some(path_str),
                                    name,
                                    size,
                                    recv.or(size),
                                    tot,
                                    Some(ok),
                                    canceled.then_some(true),
                                );
                                Ok(())
                            })
                        })),
                        &mut state_token,
                    );
                    Ok(())
                    })
                }));
                let _ = core4.add_DownloadStarting(&dl_handler, &mut dl_token);
            }
            }
            Err(e) => {
                nav_reg_res = Err(wt_err_detail(
                    ErrorDetail::new("webtab.controllerFailed").param("cause", e.to_string()),
                    format!("Failed to obtain native webview controller: {e}"),
                ));
            }
        }
        let mut token = 0i64;
        let handler = webview2_com::ZoomFactorChangedEventHandler::create(Box::new(move |controller, _| {
            catch_com("webtab.ZoomFactorChanged", || {
                if let Some(c) = controller {
                    let mut z = 1.0f64;
                    if c.ZoomFactor(&mut z).is_ok() {
                        emit_zoom(&app_z, &label_z, z);
                    }
                }
                Ok(())
            })
        }));
        let _ = pw.controller().add_ZoomFactorChanged(&handler, &mut token);
        if let Some(tx) = lock_or_recover(&reg_done).take() {
            let _ = tx.send(nav_reg_res);
        }
        });
    });
    let cleanup_open_err = |err: HubCallError| -> HubCallError {
        lock_or_recover(&PROFILES).remove(&label);
        lock_or_recover(&ISOLATED_LABELS).remove(&label);
        lock_or_recover(&NAV_TRACKERS).remove(&label);
        lock_or_recover(&INSPECT_NONCES).remove(&label);
        lock_or_recover(&MEM_TARGET_STATE).remove(&label);
        let _ = webview.clone().close();
        err
    };
    if let Err(e) = hook_res {
        return Err(cleanup_open_err(wt_err_detail(
            ErrorDetail::new("webtab.initEventsFailed").param("cause", e.to_string()),
            format!("Failed to initialize native web events: {e}"),
        )));
    }
    match tokio::time::timeout(std::time::Duration::from_secs(3), reg_rx).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => return Err(cleanup_open_err(e)),
        Ok(Err(_)) | Err(_) => return Err(cleanup_open_err(wt_err(
            "webtab.initEventsTimeout",
            "Timed out initializing native web events",
        ))),
    }
    let (mut imported, mut skipped) = (0usize, 0usize);
    if let Some(list) = cookies.filter(|c| !c.is_empty()) {
        match import_cookies_into_webview(webview.clone(), list).await {
            Ok(counts) => {
                imported = counts.0;
                skipped = counts.1;
            }
            Err(e) => return Err(cleanup_open_err(e.into())),
        }
    }
    if let Some(seq) = seq_opt {
        nav_begin_explicit(&label, seq, u.as_str());
    } else {
        nav_clear_explicit(&label);
    }
    if let Err(e) = webview.navigate(u) {
        if let Some(seq) = seq_opt {
            nav_abort_explicit(&label, seq);
        }
        return Err(cleanup_open_err(wt_err_detail(
            ErrorDetail::new("webtab.openFailed").param("cause", e.to_string()),
            format!("Failed to open web page: {e}"),
        )));
    }
    Ok(serde_json::json!({ "imported": imported, "skipped": skipped }))
}

#[tauri::command]
pub async fn webtab_open_devtools(app: AppHandle, label: String) -> WtResult<()> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    w.with_webview(|pw| {
        catch_ui("webtab.open_devtools", || unsafe {
            if let Ok(core) = pw.controller().CoreWebView2() {
                if let Ok(settings) = core.Settings() {
                    let _ = settings.SetAreDevToolsEnabled(true);
                }
                let _ = core.OpenDevToolsWindow();
            }
        });
    })
    .map_err(|e| HubCallError::from(e.to_string()))
}

/// Hint WebView2 to release idle caches while parked/hidden (`low = true`) or restore normal budget (`low = false`),
/// keeping page DOM and JS state intact without suspending execution.
/// Target/applied state is converged on the UI thread so concurrent hide/show calls never leave a live view stuck in LOW.
fn set_webview_memory_usage_low(w: &tauri::Webview, label: &str, low: bool) {
    let should_dispatch = {
        let mut map = lock_or_recover(&MEM_TARGET_STATE);
        request_mem_target(&mut map, label, low)
    };
    if !should_dispatch {
        return;
    }
    let label_ui = label.to_string();
    let label_err = label_ui.clone();
    if w.with_webview(move |pw| {
        catch_ui("webtab.memory_target", move || unsafe {
            let Some(target_low) = take_mem_target_on_ui(&mut lock_or_recover(&MEM_TARGET_STATE), &label_ui) else {
                return;
            };
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
            };
            use windows::core::Interface;
            let Ok(core) = pw.controller().CoreWebView2() else {
                return;
            };
            if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                let level = if target_low {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                };
                let _ = core19.SetMemoryUsageTargetLevel(level);
            }
        });
    })
    .is_err()
    {
        clear_mem_target_in_flight(&mut lock_or_recover(&MEM_TARGET_STATE), &label_err);
    }
}

/// Move / resize, show or hide, and cut `holes` (logical px, relative to the view) out of it
#[tauri::command]
pub async fn webtab_bounds(
    app: AppHandle,
    label: String,
    bounds: Bounds,
    visible: bool,
    holes: Option<Vec<Bounds>>,
    low_memory: Option<bool>,
) -> WtResult<()> {
    check_label(&label)?;
    let Some(w) = app.get_webview(&label) else { return Ok(()) };
    if visible {
        set_webview_memory_usage_low(&w, &label, false);
        w.set_bounds(rect(&bounds)).map_err(|e| e.to_string())?;
        let scale = w.window().scale_factor().unwrap_or(1.0);
        set_holes(&w, &bounds, holes.unwrap_or_default(), scale);
        w.show().map_err(|e| HubCallError::from(e.to_string()))
    } else {
        let res = w.hide().map_err(|e| HubCallError::from(e.to_string()));
        if let Some(low) = low_memory {
            set_webview_memory_usage_low(&w, &label, low);
        }
        res
    }
}

/// The view's window region: everything but the holes (no region at all without holes)
fn set_holes(w: &tauri::Webview, b: &Bounds, holes: Vec<Bounds>, scale: f64) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, SetWindowRgn, RGN_DIFF};
    let px = move |v: f64| (v * scale).round() as i32;
    let (bw, bh) = (px(b.w), px(b.h));
    let _ = w.with_webview(move |pw| {
        catch_ui("webtab.set_holes", move || unsafe {
            let mut hwnd = HWND::default();
            if pw.controller().ParentWindow(&mut hwnd).is_err() || hwnd.is_invalid() {
                return;
            }
            if holes.is_empty() || bw <= 0 || bh <= 0 {
                SetWindowRgn(hwnd, None, true);
                return;
            }
            let rgn = CreateRectRgn(0, 0, bw, bh);
            if rgn.is_invalid() {
                return;
            }
            for h in &holes {
                let x1 = px(h.x).max(0);
                let y1 = px(h.y).max(0);
                let x2 = px(h.x + h.w).min(bw);
                let y2 = px(h.y + h.h).min(bh);
                if x2 <= x1 || y2 <= y1 {
                    continue;
                }
                let cut = if h.r > 0.5 {
                    let d = px(h.r * 2.0).min(x2 - x1).min(y2 - y1).max(0);
                    CreateRoundRectRgn(x1, y1, x2, y2, d, d)
                } else {
                    CreateRectRgn(x1, y1, x2, y2)
                };
                if cut.is_invalid() {
                    continue;
                }
                CombineRgn(Some(rgn), Some(rgn), Some(cut), RGN_DIFF);
                let _ = DeleteObject(cut.into());
            }
            // The system owns the region only if SetWindowRgn succeeds (non-zero); otherwise we must free it to avoid leaking GDI handles.
            if SetWindowRgn(hwnd, Some(rgn), true) == 0 {
                let _ = DeleteObject(rgn.into());
            }
        });
    });
}

/// JPEG of the page as a data URL, shown in place of the view while a modal covers it
/// Toggle isolated Design Mode element inspection overlay on a Windows child webview.
/// Injects an ephemeral nonce-bound script only while enabled; removes listeners and clears nonce on disable.
#[tauri::command]
pub async fn webtab_toggle_inspect(app: AppHandle, label: String, enabled: bool) -> WtResult<bool> {
    use windows::core::HSTRING;
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let script = if !enabled {
        lock_or_recover(&INSPECT_NONCES).remove(&label);
        r#"(function(){
            if (window.__yiDesignModeCleanup) { try { window.__yiDesignModeCleanup(); } catch(_){} delete window.__yiDesignModeCleanup; }
            const el = document.getElementById('__yi_design_overlay');
            if (el) el.remove();
        })()"#.to_string()
    } else {
        use sha2::{Digest, Sha256};
        let seq = NEXT_DL_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = Sha256::new();
        h.update(std::process::id().to_le_bytes());
        h.update(seq.to_le_bytes());
        h.update(nanos.to_le_bytes());
        h.update(label.as_bytes());
        let nonce: String = h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect();
        lock_or_recover(&INSPECT_NONCES).insert(label.clone(), nonce.clone());
        format!(
            r#"(function(NONCE){{
                if (window.__yiDesignModeCleanup) {{ try {{ window.__yiDesignModeCleanup(); }} catch(_){{}} }}
                const box = document.createElement('div');
                box.id = '__yi_design_overlay';
                box.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483647;border:2px solid #2563eb;background:rgba(37,99,235,0.10);border-radius:3px;display:none;box-sizing:border-box;';
                const tip = document.createElement('div');
                tip.style.cssText = 'position:absolute;left:0;top:-22px;background:#1e293b;color:#f8fafc;font:11px/1.3 ui-monospace,monospace;padding:2px 6px;border-radius:4px;white-space:nowrap;';
                box.appendChild(tip);
                (document.documentElement || document.body).appendChild(box);
                function cssSelector(node) {{
                    if (node.id && /^[A-Za-z_][\w-]*$/.test(node.id)) return '#' + node.id;
                    const parts = [];
                    let cur = node;
                    while (cur && cur.nodeType === 1 && parts.length < 5) {{
                        let seg = cur.tagName.toLowerCase();
                        if (cur.id && /^[A-Za-z_][\w-]*$/.test(cur.id)) {{ parts.unshift('#' + cur.id); break; }}
                        const cls = typeof cur.className === 'string' ? cur.className.trim().split(/\s+/).filter(Boolean).slice(0, 2) : [];
                        if (cls.length) seg += '.' + cls.join('.');
                        parts.unshift(seg);
                        cur = cur.parentElement;
                    }}
                    return parts.join(' > ');
                }}
                const onMove = (ev) => {{
                    const el = document.elementFromPoint(ev.clientX, ev.clientY);
                    if (!el || el === box || box.contains(el)) {{ box.style.display = 'none'; return; }}
                    const r = el.getBoundingClientRect();
                    box.style.display = 'block';
                    box.style.left = r.left + 'px'; box.style.top = r.top + 'px';
                    box.style.width = Math.max(2, r.width) + 'px'; box.style.height = Math.max(2, r.height) + 'px';
                    tip.textContent = (el.tagName || 'node').toLowerCase() + '  ' + Math.round(r.width) + 'x' + Math.round(r.height);
                    tip.style.top = r.top < 26 ? (r.height + 4) + 'px' : '-22px';
                }};
                const onClick = (ev) => {{
                    ev.preventDefault(); ev.stopPropagation(); ev.stopImmediatePropagation();
                    box.style.display = 'none';
                    const el = document.elementFromPoint(ev.clientX, ev.clientY);
                    if (!el) return;
                    const r = el.getBoundingClientRect();
                    const cs = window.getComputedStyle(el);
                    let component = null, sourceFile = null, sourceLine = null, sourceColumn = null;
                    try {{
                        const fk = Object.keys(el).find(k => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$'));
                        if (fk) {{
                            let f = el[fk], hops = 0;
                            while (f && hops++ < 24) {{
                                if (!sourceFile && f._debugSource && f._debugSource.fileName) {{
                                    sourceFile = String(f._debugSource.fileName);
                                    sourceLine = Number(f._debugSource.lineNumber) || null;
                                    sourceColumn = Number(f._debugSource.columnNumber) || null;
                                }}
                                const t = f.type;
                                if (!component && t && (typeof t === 'function' || typeof t === 'object')) {{
                                    const nm = t.displayName || t.name;
                                    if (nm && /^[A-Z]/.test(nm)) component = String(nm);
                                }}
                                if (component && sourceFile) break;
                                f = f.return || f._debugOwner;
                            }}
                        }}
                    }} catch(_){{}}
                    try {{
                        if (!component && el.__vueParentComponent) {{
                            const t = el.__vueParentComponent.type || {{}};
                            component = t.name || t.__name || null;
                            if (!sourceFile && t.__file) sourceFile = String(t.__file);
                        }}
                    }} catch(_){{}}
                    const styleKeys = ['display','position','width','height','margin','padding','fontSize','fontWeight','lineHeight','color','backgroundColor','border','borderRadius','gap','flexDirection','alignItems','justifyContent'];
                    const computedStyles = {{}};
                    for (const k of styleKeys) {{
                        const v = cs[k];
                        if (v && v !== 'none' && v !== 'normal' && v !== '0px' && v !== 'auto' && v !== 'rgba(0, 0, 0, 0)') computedStyles[k] = v;
                    }}
                    let html = ''; try {{ html = String(el.outerHTML || '').slice(0, 2048); }} catch(_){{}}
                    let text = ''; try {{ text = String(el.innerText || el.textContent || '').trim().slice(0, 300); }} catch(_){{}}
                    const msg = JSON.stringify({{
                        __yiInspectNonce: NONCE,
                        picked: {{
                            tag: (el.tagName || '').toLowerCase(),
                            id: el.id || null,
                            classes: typeof el.className === 'string' ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 12) : [],
                            selector: cssSelector(el),
                            component, sourceFile, sourceLine, sourceColumn,
                            outerHtml: html, text, url: location.href, computedStyles,
                            rect: {{ x: Math.round(r.left), y: Math.round(r.top), width: Math.round(r.width), height: Math.round(r.height), viewportWidth: window.innerWidth, viewportHeight: window.innerHeight, devicePixelRatio: window.devicePixelRatio || 1 }}
                        }}
                    }});
                    if (window.chrome && window.chrome.webview) window.chrome.webview.postMessage(msg);
                }};
                const onKey = (ev) => {{
                    if (ev.key === 'Escape') {{
                        if (window.__yiDesignModeCleanup) window.__yiDesignModeCleanup();
                        if (window.chrome && window.chrome.webview) window.chrome.webview.postMessage(JSON.stringify({{ __yiInspectNonce: NONCE, kind: 'cancel' }}));
                    }}
                }};
                window.addEventListener('mousemove', onMove, true);
                window.addEventListener('click', onClick, true);
                window.addEventListener('keydown', onKey, true);
                window.__yiDesignModeCleanup = () => {{
                    window.removeEventListener('mousemove', onMove, true);
                    window.removeEventListener('click', onClick, true);
                    window.removeEventListener('keydown', onKey, true);
                    box.remove();
                }};
            }})({nonce:?})"#,
        )
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    w.with_webview(move |pw| {
        catch_ui("webtab.toggle_inspect", move || unsafe {
            let res = (|| -> windows::core::Result<()> {
                let core = pw.controller().CoreWebView2()?;
                let h = HSTRING::from(script);
                core.ExecuteScript(&h, None)
            })();
            let _ = tx.send(res.map_err(|e| e.to_string()));
        });
    })
    .map_err(|e| e.to_string())?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .map_err(|_| wt_err("webtab.inspectTimeout", "Design mode toggle timed out"))?
        .map_err(|_| wt_err("webtab.inspectFailed", "Design mode toggle failed"))??;
    Ok(enabled)
}

#[tauri::command]
pub async fn webtab_capture(app: AppHandle, label: String) -> WtResult<String> {
    use base64::Engine;
    use webview2_com::CapturePreviewCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG;
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};

    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<Vec<u8>, String>>();
    w.with_webview(move |pw| {
        catch_ui("webtab.capture", move || unsafe {
            let start = || -> windows::core::Result<()> {
                let core = pw.controller().CoreWebView2()?;
                let stream: IStream = CreateStreamOnHGlobal(Default::default(), true)?;
                let s2 = stream.clone();
                let tx_slot = std::sync::Arc::new(Mutex::new(Some(tx)));
                let handler = CapturePreviewCompletedHandler::create(Box::new(move |r| {
                    catch_com("webtab.CapturePreviewCompleted", || {
                        let read = || -> Result<Vec<u8>, String> {
                            r.map_err(|e| e.to_string())?;
                            let mut st = STATSTG::default();
                            s2.Stat(&mut st, STATFLAG_NONAME).map_err(|e| e.to_string())?;
                            let sz = usize::try_from(st.cbSize).unwrap_or(usize::MAX);
                            if sz > MAX_CAPTURE_BYTES {
                                return Err(format!("Screenshot too large ({sz} bytes)"));
                            }
                            s2.Seek(0, STREAM_SEEK_SET, None).map_err(|e| e.to_string())?;
                            let mut buf = vec![0u8; sz];
                            let mut got = 0u32;
                            s2.Read(buf.as_mut_ptr() as _, buf.len() as u32, Some(&mut got))
                                .ok()
                                .map_err(|e| e.to_string())?;
                            buf.truncate(got as usize);
                            Ok(buf)
                        };
                        if let Some(tx) = lock_or_recover(&tx_slot).take() {
                            let _ = tx.send(read());
                        }
                        Ok(())
                    })
                }));
                core.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG, &stream, &handler)
            };
            if let Err(e) = start() {
                eprintln!("webtab capture: {e}");
            }
        });
    })
    .map_err(|e| e.to_string())?;
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .map_err(|_| wt_err("webtab.captureTimeout", "Screenshot timed out"))?
        .map_err(|_| wt_err("webtab.captureFailed", "Screenshot failed"))??;
    Ok(format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// back / forward / reload / go (with url) / focus
#[tauri::command]
pub async fn webtab_nav(
    app: AppHandle,
    label: String,
    action: String,
    url: Option<String>,
    nav_seq: Option<u64>,
) -> WtResult<()> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let seq_opt = nav_seq.filter(|&s| s > 0);
    match action.as_str() {
        "back" => {
            nav_clear_explicit(&label);
            w.eval("history.back()").map_err(|e| HubCallError::from(e.to_string()))
        }
        "forward" => {
            nav_clear_explicit(&label);
            w.eval("history.forward()").map_err(|e| HubCallError::from(e.to_string()))
        }
        "reload" => {
            nav_clear_explicit(&label);
            let cur = w.url().ok();
            if should_reload_current_url(cur.as_ref()) {
                w.reload().map_err(|e| HubCallError::from(e.to_string()))
            } else if let Some(raw) = url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let u = parse(&app, raw)?;
                w.navigate(u).map_err(|e| HubCallError::from(e.to_string()))
            } else {
                w.reload().map_err(|e| HubCallError::from(e.to_string()))
            }
        }
        "focus" => w.set_focus().map_err(|e| HubCallError::from(e.to_string())),
        "go" => {
            let u = parse(&app, url.as_deref().unwrap_or(""))?;
            if let Some(seq) = seq_opt {
                nav_begin_explicit(&label, seq, u.as_str());
            } else {
                nav_clear_explicit(&label);
            }
            let nav_res = if u.fragment().is_some() && w.url().ok().as_ref() == Some(&u) {
                w.reload()
            } else {
                w.navigate(u)
            };
            if let Err(e) = nav_res {
                if let Some(seq) = seq_opt {
                    nav_abort_explicit(&label, seq);
                }
                return Err(e.to_string().into());
            }
            Ok(())
        }
        _ => Err(wt_err_detail(
            ErrorDetail::new("common.unknownAction").param("action", action.clone()),
            format!("Unknown action: {action}"),
        )),
    }
}

#[tauri::command]
pub async fn webtab_set_zoom(app: AppHandle, label: String, zoom: f64) -> WtResult<()> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let clamped = if zoom.is_finite() { zoom.clamp(0.25, 3.0) } else { 1.0 };
    w.set_zoom(clamped).map_err(|e| HubCallError::from(e.to_string()))
}

#[tauri::command]
pub async fn webtab_downloads_dir(app: AppHandle) -> WtResult<String> {
    app.path()
        .download_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| HubCallError::from(e.to_string()))
}

fn strip_windows_verbatim(s: &str) -> String {
    match s.strip_prefix(r"\\?\") {
        Some(r) if r.as_bytes().get(1) == Some(&b':') => r.to_string(),
        Some(r) if r.starts_with(r"UNC\") => format!(r"\\{}", &r[4..]),
        _ => s.to_string(),
    }
}

fn normalize_windows_shell_path(s: &str) -> String {
    strip_windows_verbatim(s).replace('/', "\\")
}

fn windows_reveal_fallback_parent(clean: &str) -> Option<String> {
    let is_drive = |s: &str| s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':';
    let trimmed = clean.trim_end_matches('\\');
    if trimmed.is_empty() || is_drive(trimmed) {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix(r"\\") {
        let parts: Vec<&str> = rest.split('\\').filter(|p| !p.is_empty()).collect();
        if parts.len() <= 2 {
            return None;
        }
    }
    let idx = trimmed.rfind('\\')?;
    let parent = &trimmed[..idx];
    if parent.is_empty() {
        return None;
    }
    if is_drive(parent) {
        Some(format!("{parent}\\"))
    } else {
        Some(parent.to_string())
    }
}

#[tauri::command]
pub async fn webtab_open_path(path: String, reveal: bool) -> WtResult<()> {
    let raw = path.trim();
    if raw.is_empty() {
        return Err(wt_err("fs.pathRequired", "Path cannot be empty"));
    }
    let p = PathBuf::from(raw);
    if !p.exists() {
        return Err(wt_err_detail(
            ErrorDetail::new("fs.fileNotFound").param("path", p.display().to_string()),
            format!("File not found: {}", p.display()),
        ));
    }
    tauri::async_runtime::spawn_blocking(move || -> WtResult<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::{w, PCWSTR};
        use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
        use windows::Win32::UI::Shell::Common::ITEMIDLIST;
        use windows::Win32::UI::Shell::{
            ILClone, ILCreateFromPathW, ILFindLastID, ILFree, ILRemoveLastID, SHOpenFolderAndSelectItems, ShellExecuteW,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        struct ComGuard;
        impl Drop for ComGuard {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }

        struct PidlGuard(*mut ITEMIDLIST);
        impl Drop for PidlGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { ILFree(Some(self.0 as *const _)) };
                }
            }
        }

        fn run_in_sta<F>(f: F) -> WtResult<()>
        where
            F: FnOnce() -> WtResult<()> + Send + 'static,
        {
            unsafe {
                let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                if hr == RPC_E_CHANGED_MODE {
                    return std::thread::spawn(move || {
                        let hr_sta = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                        if hr_sta != S_OK && hr_sta != S_FALSE {
                            return Err(wt_err_detail(
                                ErrorDetail::new("webtab.comInitFailed").param("cause", format!("{hr_sta:?}")),
                                format!("COM initialization failed: {hr_sta:?}"),
                            ));
                        }
                        let _com = ComGuard;
                        f()
                    })
                    .join()
                    .map_err(|_| {
                        wt_err_detail(
                            ErrorDetail::new("webtab.comInitFailed").param("cause", "STA worker thread panicked"),
                            "COM initialization failed: STA worker thread panicked",
                        )
                    })?;
                }
                if hr != S_OK && hr != S_FALSE {
                    return Err(wt_err_detail(
                        ErrorDetail::new("webtab.comInitFailed").param("cause", format!("{hr:?}")),
                        format!("COM initialization failed: {hr:?}"),
                    ));
                }
                let _com = ComGuard;
                f()
            }
        }

        unsafe fn try_open_parent_dir(clean: &str) -> bool {
            let Some(parent_dir) = windows_reveal_fallback_parent(clean) else {
                return false;
            };
            if !Path::new(&parent_dir).is_dir() {
                return false;
            }
            let parent_w: Vec<u16> = std::ffi::OsStr::new(&parent_dir).encode_wide().chain(Some(0)).collect();
            let rc = ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(parent_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
            (rc.0 as isize) > 32
        }

        let resolved = std::fs::canonicalize(&p).unwrap_or(p);
        let clean = normalize_windows_shell_path(&resolved.to_string_lossy());
        run_in_sta(move || unsafe {
            let wide: Vec<u16> = std::ffi::OsStr::new(&clean).encode_wide().chain(Some(0)).collect();
            if reveal {
                let full_pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
                if full_pidl.is_null() {
                    if try_open_parent_dir(&clean) {
                        return Ok(());
                    }
                    return Err(wt_err_detail(
                        ErrorDetail::new("webtab.locatePathFailed").param("path", clean.clone()),
                        format!("Unable to locate path: {clean}"),
                    ));
                }
                // Keep `full_pidl` alive past `SHOpenFolderAndSelectItems`: `ILFindLastID` returns a pointer inside it.
                let _full_guard = PidlGuard(full_pidl);
                let parent_pidl = ILClone(full_pidl as *const _);
                let _parent_guard = PidlGuard(parent_pidl);

                let res = if !parent_pidl.is_null() && ILRemoveLastID(Some(parent_pidl)).as_bool() {
                    let child_pidl = ILFindLastID(full_pidl as *const _);
                    if !child_pidl.is_null() && (*child_pidl).mkid.cb != 0 {
                        // Explicit `(parent, [child])` avoids `cidl=0` ambiguity on SFGAO_FOLDER archives (`.zip`/`.7z`/`.rar`) and directories.
                        let child_ptr = child_pidl as *const ITEMIDLIST;
                        SHOpenFolderAndSelectItems(parent_pidl as *const _, Some(&[child_ptr]), 0)
                    } else {
                        SHOpenFolderAndSelectItems(full_pidl as *const _, None, 0)
                    }
                } else {
                    SHOpenFolderAndSelectItems(full_pidl as *const _, None, 0)
                };

                if let Err(e) = res {
                    if try_open_parent_dir(&clean) {
                        return Ok(());
                    }
                    return Err(wt_err_detail(
                        ErrorDetail::new("webtab.openFolderFailed").param("cause", e.to_string()),
                        format!("Failed to open containing folder: {e}"),
                    ));
                }
                return Ok(());
            }
            let rc = ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
            if (rc.0 as isize) <= 32 {
                return Err(wt_err_detail(
                    ErrorDetail::new("webtab.openFileFailed").param("code", rc.0 as isize),
                    format!("Failed to open file (code {})", rc.0 as isize),
                ));
            }
            Ok(())
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn webtab_cancel_download(app: AppHandle, label: String, download_id: String) -> WtResult<()> {
    if !label.trim().is_empty() {
        check_label(&label)?;
    }
    if download_id.trim().is_empty() {
        return Err(wt_err("webtab.missingDownloadId", "Missing download ID"));
    }
    let w = app
        .get_webview(&label)
        .or_else(|| app.get_webview("main"))
        .ok_or_else(|| wt_err("webtab.windowNotFound", "Window not found"))?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let tx_slot = std::sync::Arc::new(Mutex::new(Some(tx)));
    let dl_id = download_id;
    w.with_webview(move |_| {
        catch_ui("webtab.cancel_download", move || {
            let opt = ACTIVE_DOWNLOADS.with(|map| {
                map.try_borrow()
                    .ok()
                    .and_then(|g| g.get(&dl_id).map(|e| e.op.clone()))
            });
            let res = match opt {
                Some(op) => unsafe { op.Cancel().map_err(|e| e.to_string()) },
                None => Ok(()),
            };
            if let Some(tx) = lock_or_recover(&tx_slot).take() {
                let _ = tx.send(res);
            }
        });
    })
    .map_err(|e| e.to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .map_err(|_| wt_err("webtab.cancelDownloadTimeout", "Timed out canceling download"))?
        .map_err(|_| wt_err("webtab.cancelDownloadFailed", "Failed to cancel download"))?
        .map_err(HubCallError::from)
}

#[tauri::command]
pub async fn webtab_close(app: AppHandle, label: String) -> WtResult<()> {
    check_label(&label)?;
    lock_or_recover(&PROFILES).remove(&label);
    lock_or_recover(&ISOLATED_LABELS).remove(&label);
    lock_or_recover(&NAV_TRACKERS).remove(&label);
    lock_or_recover(&INSPECT_NONCES).remove(&label);
    lock_or_recover(&MEM_TARGET_STATE).remove(&label);
    if let Some(w) = app.get_webview(&label) {
        w.close().map_err(|e| e.to_string())?;
    }
    if let Some(main) = app.get_webview("main") {
        let app2 = app.clone();
        let lbl2 = label;
        let _ = main.with_webview(move |_| {
            catch_ui("webtab.close_reconcile", move || unsafe {
                reconcile_downloads_for_label(&app2, &lbl2, false);
            });
        });
    }
    Ok(())
}

/// Close every web tab webview: the frontend calls this when it (re)loads, so tabs of a previous page don't linger
#[tauri::command]
pub async fn webtab_reset(app: AppHandle) {
    lock_or_recover(&PROFILES).clear();
    lock_or_recover(&ISOLATED_LABELS).clear();
    lock_or_recover(&NAV_TRACKERS).clear();
    lock_or_recover(&INSPECT_NONCES).clear();
    lock_or_recover(&MEM_TARGET_STATE).clear();
    if let Some(m) = app.get_webview("main") {
        let _ = m.with_webview(|_| {
            catch_ui("webtab.reset_downloads", || {
                ACTIVE_DOWNLOADS.with(|map| {
                    if let Ok(mut g) = map.try_borrow_mut() {
                        g.clear();
                    }
                });
            });
        });
    }
    for (label, w) in app.webviews() {
        if label.starts_with(PREFIX) {
            let _ = w.close();
        }
    }
}

/// Query cookies directly from WebView2's `ICoreWebView2CookieManager` so raw `Domain`
/// (leading `.` for domain cookies vs no leading `.` for host-only cookies) is preserved verbatim.
async fn list_cookies_from_webview(w: &tauri::Webview, uri: Option<String>) -> Result<Vec<NativeCookie>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<Vec<NativeCookie>, String>>();
    let tx_err = std::sync::Arc::new(Mutex::new(Some(tx)));
    let tx_cb = tx_err.clone();
    w.with_webview(move |pw| {
        catch_ui("webtab.cookies_list", move || unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                ICoreWebView2Cookie, ICoreWebView2_2, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
                COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
            };
            use webview2_com::{take_pwstr, GetCookiesCompletedHandler};
            use windows::core::{HSTRING, Interface, PCWSTR, PWSTR};

            let read_cookie = |cookie: &ICoreWebView2Cookie| -> windows::core::Result<NativeCookie> {
                let mut name_p = PWSTR::null();
                cookie.Name(&mut name_p)?;
                let name = take_pwstr(name_p);

                let mut val_p = PWSTR::null();
                cookie.Value(&mut val_p)?;
                let value = take_pwstr(val_p);

                let mut dom_p = PWSTR::null();
                cookie.Domain(&mut dom_p)?;
                let domain = take_pwstr(dom_p);

                let mut path_p = PWSTR::null();
                cookie.Path(&mut path_p)?;
                let raw_path = take_pwstr(path_p);
                let path = if raw_path.is_empty() { "/".to_string() } else { raw_path };

                let mut http_only = Default::default();
                cookie.IsHttpOnly(&mut http_only)?;

                let mut secure = Default::default();
                cookie.IsSecure(&mut secure)?;

                let mut same_site_raw = COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX;
                cookie.SameSite(&mut same_site_raw)?;
                let same_site = match same_site_raw {
                    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT => Some("Strict".to_string()),
                    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX => Some("Lax".to_string()),
                    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE => Some("None".to_string()),
                    _ => None,
                };

                let mut is_session = Default::default();
                cookie.IsSession(&mut is_session)?;

                let mut exp = 0.0f64;
                cookie.Expires(&mut exp)?;
                let expires = if is_session.as_bool() || !exp.is_finite() || exp <= 0.0 {
                    None
                } else {
                    Some(exp)
                };

                Ok(NativeCookie {
                    name,
                    value,
                    domain,
                    path,
                    expires,
                    http_only: http_only.as_bool(),
                    secure: secure.as_bool(),
                    same_site,
                    partition_key: None,
                })
            };

            let start = || -> windows::core::Result<()> {
                let core2 = pw.controller().CoreWebView2()?.cast::<ICoreWebView2_2>()?;
                let manager = core2.CookieManager()?;
                let uri_hstr = uri.as_deref().map(HSTRING::from);
                let uri_pcwstr = match uri_hstr.as_ref() {
                    Some(h) => PCWSTR::from_raw(h.as_ptr()),
                    None => PCWSTR::null(),
                };
                let tx_done = tx_cb.clone();
                let handler = GetCookiesCompletedHandler::create(Box::new(move |hr, list_opt| {
                    catch_com("webtab.GetCookiesCompleted", || {
                        let out = (|| -> Result<Vec<NativeCookie>, String> {
                            hr.map_err(|e| e.to_string())?;
                            let Some(list) = list_opt else {
                                return Ok(Vec::new());
                            };
                            let mut count = 0u32;
                            list.Count(&mut count).map_err(|e| e.to_string())?;
                            let mut cookies = Vec::with_capacity(count as usize);
                            for i in 0..count {
                                if let Ok(item) = list.GetValueAtIndex(i) {
                                    if let Ok(nc) = read_cookie(&item) {
                                        cookies.push(nc);
                                    }
                                }
                            }
                            Ok(cookies)
                        })();
                        if let Some(tx) = lock_or_recover(&tx_done).take() {
                            let _ = tx.send(out);
                        }
                        Ok(())
                    })
                }));
                let res = manager.GetCookies(uri_pcwstr, &handler);
                drop(uri_hstr);
                res
            };
            if let Err(e) = start() {
                if let Some(tx) = lock_or_recover(&tx_err).take() {
                    let _ = tx.send(Err(e.to_string()));
                }
            }
        });
    })
    .map_err(|e| e.to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .map_err(|_| "Timed out reading WebView2 cookies".to_string())?
        .map_err(|_| "Failed to read WebView2 cookies".to_string())?
}

/// Write normalized cookies directly via `ICoreWebView2CookieManager::CreateCookie` + `AddOrUpdateCookie`
/// so leading `.` domain cookies and host-only cookies keep their exact scope.
async fn write_cookies_to_webview(
    w: &tauri::Webview,
    cookies: Vec<NormalizedWin32Cookie>,
) -> Result<(usize, usize), String> {
    if cookies.is_empty() {
        return Ok((0, 0));
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(usize, usize), String>>();
    let tx_slot = std::sync::Arc::new(Mutex::new(Some(tx)));
    w.with_webview(move |pw| {
        catch_ui("webtab.cookies_write", move || unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                ICoreWebView2_2, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
                COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
            };
            use windows::core::{HSTRING, Interface};

            let res = (|| -> windows::core::Result<(usize, usize)> {
                let core2 = pw.controller().CoreWebView2()?.cast::<ICoreWebView2_2>()?;
                let manager = core2.CookieManager()?;
                let mut imported = 0usize;
                let mut skipped = 0usize;
                for c in &cookies {
                    let name = HSTRING::from(&c.name);
                    let value = HSTRING::from(&c.value);
                    let domain = HSTRING::from(&c.domain);
                    let path = HSTRING::from(&c.path);
                    let Ok(item) = manager.CreateCookie(&name, &value, &domain, &path) else {
                        skipped += 1;
                        continue;
                    };
                    if let Some(exp) = c.expires {
                        let _ = item.SetExpires(exp);
                    }
                    let _ = item.SetIsHttpOnly(c.http_only);
                    let _ = item.SetIsSecure(c.secure);
                    if let Some(ss) = c.same_site {
                        let kind = match ss {
                            "Strict" => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
                            "Lax" => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
                            _ => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE,
                        };
                        let _ = item.SetSameSite(kind);
                    }
                    if manager.AddOrUpdateCookie(&item).is_ok() {
                        imported += 1;
                    } else {
                        skipped += 1;
                    }
                }
                Ok((imported, skipped))
            })();
            if let Some(tx) = lock_or_recover(&tx_slot).take() {
                let _ = tx.send(res.map_err(|e| e.to_string()));
            }
        });
    })
    .map_err(|e| e.to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .map_err(|_| "Timed out writing WebView2 cookies".to_string())?
        .map_err(|_| "Failed to write WebView2 cookies".to_string())?
}

async fn delete_cookie_from_webview(
    w: &tauri::Webview,
    name: String,
    domain: String,
    path: String,
) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let tx_slot = std::sync::Arc::new(Mutex::new(Some(tx)));
    w.with_webview(move |pw| {
        catch_ui("webtab.cookies_delete", move || unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
            use windows::core::{HSTRING, Interface};

            let res = (|| -> windows::core::Result<()> {
                let core2 = pw.controller().CoreWebView2()?.cast::<ICoreWebView2_2>()?;
                let manager = core2.CookieManager()?;
                let item = manager.CreateCookie(
                    &HSTRING::from(&name),
                    &HSTRING::new(),
                    &HSTRING::from(&domain),
                    &HSTRING::from(&path),
                )?;
                manager.DeleteCookie(&item)
            })();
            if let Some(tx) = lock_or_recover(&tx_slot).take() {
                let _ = tx.send(res.map_err(|e| e.to_string()));
            }
        });
    })
    .map_err(|e| e.to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .map_err(|_| "Timed out deleting WebView2 cookie".to_string())?
        .map_err(|_| "Failed to delete WebView2 cookie".to_string())?
}

async fn clear_cookies_on_webview(w: &tauri::Webview) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let tx_slot = std::sync::Arc::new(Mutex::new(Some(tx)));
    w.with_webview(move |pw| {
        catch_ui("webtab.cookies_clear", move || unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
            use windows::core::Interface;

            let res = (|| -> windows::core::Result<()> {
                let core2 = pw.controller().CoreWebView2()?.cast::<ICoreWebView2_2>()?;
                core2.CookieManager()?.DeleteAllCookies()
            })();
            if let Some(tx) = lock_or_recover(&tx_slot).take() {
                let _ = tx.send(res.map_err(|e| e.to_string()));
            }
        });
    })
    .map_err(|e| e.to_string())?;
    let res = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .map_err(|_| "Timed out clearing WebView2 cookies".to_string())?
        .map_err(|_| "Failed to clear WebView2 cookies".to_string())?;
    res?;
    // Flush WebView2's CookieManager IPC queue before returning so temporary webviews persist the clear before closing.
    let _ = list_cookies_from_webview(w, None).await;
    Ok(())
}

#[tauri::command]
pub async fn webtab_cookies_list(
    app: AppHandle,
    label: String,
    url: Option<String>,
    all: bool,
) -> WtResult<Vec<NativeCookie>> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let target_url = if all {
        None
    } else {
        let raw = url.as_deref().map(str::trim).filter(|s| !s.is_empty());
        match raw {
            Some(s) => Some(
                Url::parse(s)
                    .map_err(|_| wt_err("webtab.invalidUrl", "Invalid URL"))?
                    .to_string(),
            ),
            None => w
                .url()
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
                .map(|u| u.to_string()),
        }
    };
    list_cookies_from_webview(&w, target_url).await.map_err(HubCallError::from)
}

#[tauri::command]
pub async fn webtab_cookies_set(
    app: AppHandle,
    label: String,
    cookie: NativeCookie,
    url: Option<String>,
) -> WtResult<()> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let fallback = url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| w.url().ok().map(|u| u.to_string()));
    let c = normalize_native_cookie_for_write(&cookie, fallback.as_deref())?;
    let (imported, _) = write_cookies_to_webview(&w, vec![c]).await.map_err(HubCallError::from)?;
    if imported == 0 {
        return Err(HubCallError::from("WebView2 rejected this cookie".to_string()));
    }
    Ok(())
}

async fn import_cookies_into_webview(w: tauri::Webview, cookies: Vec<NativeCookie>) -> Result<(usize, usize), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut normalized = Vec::with_capacity(cookies.len());
    let mut pre_skipped = 0usize;
    for c in &cookies {
        if c.partition_key.is_some() || c.expires.is_some_and(|t| t > 0.0 && t < now) {
            pre_skipped += 1;
            continue;
        }
        match normalize_native_cookie_for_write(c, None) {
            Ok(parsed) => normalized.push(parsed),
            Err(_) => pre_skipped += 1,
        }
    }
    let (imported, write_skipped) = write_cookies_to_webview(&w, normalized).await?;
    Ok((imported, pre_skipped + write_skipped))
}

#[tauri::command]
pub async fn webtab_cookies_import(
    app: AppHandle,
    label: String,
    cookies: Vec<NativeCookie>,
) -> WtResult<serde_json::Value> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let (imported, skipped) = import_cookies_into_webview(w, cookies).await?;
    Ok(serde_json::json!({ "imported": imported, "skipped": skipped }))
}

#[tauri::command]
pub async fn webtab_cookies_delete(
    app: AppHandle,
    label: String,
    name: String,
    domain: String,
    path: String,
) -> WtResult<()> {
    check_label(&label)?;
    if name.trim().is_empty() {
        return Err(wt_err("webtab.missingCookieName", "Missing cookie name"));
    }
    if domain.trim().is_empty() {
        return Err(wt_err("webtab.missingCookieDomain", "Missing cookie domain"));
    }
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    let p = if path.trim().is_empty() { "/".to_string() } else { path.trim().to_string() };
    delete_cookie_from_webview(&w, name, domain.trim().to_string(), p)
        .await
        .map_err(HubCallError::from)
}

async fn clear_data_on_webview(w: tauri::Webview, scope: &str) -> WtResult<()> {
    use webview2_com::ClearBrowsingDataCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Profile2, ICoreWebView2_13, COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
    };
    use windows::core::Interface;

    match scope {
        "all" => {
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
            let tx_err = std::sync::Arc::new(Mutex::new(Some(tx)));
            let tx_cb = tx_err.clone();
            w.with_webview(move |pw| {
                catch_ui("webtab.clear_all", move || unsafe {
                    let start = || -> windows::core::Result<()> {
                        let core = pw.controller().CoreWebView2()?;
                        let profile = core.cast::<ICoreWebView2_13>()?.Profile()?.cast::<ICoreWebView2Profile2>()?;
                        let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |r| {
                            catch_com("webtab.ClearBrowsingDataAllCompleted", || {
                                if let Some(tx) = lock_or_recover(&tx_cb).take() {
                                    let _ = tx.send(r.map_err(|e| e.to_string()));
                                }
                                Ok(())
                            })
                        }));
                        profile.ClearBrowsingDataAll(&handler)
                    };
                    if let Err(e) = start() {
                        if let Some(tx) = lock_or_recover(&tx_err).take() {
                            let _ = tx.send(Err(e.to_string()));
                        }
                    }
                });
            })
            .map_err(|e| e.to_string())?;
            tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                .await
                .map_err(|_| wt_err("webtab.clearCacheTimeout", "Timed out clearing browsing data"))?
                .map_err(|_| wt_err("webtab.clearCacheFailed", "Failed to clear browsing data"))?
                .map_err(HubCallError::from)
        }
        "cookies" => clear_cookies_on_webview(&w).await.map_err(HubCallError::from),
        "cache" => {
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
            let tx_err = std::sync::Arc::new(Mutex::new(Some(tx)));
            let tx_cb = tx_err.clone();
            w.with_webview(move |pw| {
                catch_ui("webtab.clear_cache", move || unsafe {
                    let start = || -> windows::core::Result<()> {
                        let core = pw.controller().CoreWebView2()?;
                        let profile = core.cast::<ICoreWebView2_13>()?.Profile()?.cast::<ICoreWebView2Profile2>()?;
                        let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |r| {
                            catch_com("webtab.ClearBrowsingDataCompleted", || {
                                if let Some(tx) = lock_or_recover(&tx_cb).take() {
                                    let _ = tx.send(r.map_err(|e| e.to_string()));
                                }
                                Ok(())
                            })
                        }));
                        profile.ClearBrowsingData(COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE, &handler)
                    };
                    if let Err(e) = start() {
                        if let Some(tx) = lock_or_recover(&tx_err).take() {
                            let _ = tx.send(Err(e.to_string()));
                        }
                    }
                });
            })
            .map_err(|e| e.to_string())?;
            tokio::time::timeout(std::time::Duration::from_secs(3), rx)
                .await
                .map_err(|_| wt_err("webtab.clearCacheTimeout", "Timed out clearing cache"))?
                .map_err(|_| wt_err("webtab.clearCacheFailed", "Failed to clear cache"))?
                .map_err(HubCallError::from)
        }
        _ => Err(wt_err("webtab.unknownClearScope", "Unknown clear scope")),
    }
}

#[tauri::command]
pub async fn webtab_clear_data(app: AppHandle, label: String, scope: String) -> WtResult<()> {
    check_label(&label)?;
    let isolated = lock_or_recover(&ISOLATED_LABELS).contains(&label);
    can_clear_webtab_label(isolated)?;
    let w = app.get_webview(&label).ok_or_else(|| wt_err("webtab.closed", "Web page is closed"))?;
    clear_data_on_webview(w, &scope).await
}

#[tauri::command]
pub async fn webtab_clear_profile_data(app: AppHandle, profile_id: String, scope: String) -> WtResult<()> {
    if !matches!(scope.as_str(), "all" | "cookies" | "cache") {
        return Err(wt_err("webtab.unknownClearScope", "Unknown clear scope"));
    }
    let dir = profile_dir(&app, &profile_id)?;
    let live_label = lock_or_recover(&PROFILES)
        .iter()
        .find_map(|(k, v)| (v == &profile_id).then(|| k.clone()));
    if let Some(w) = live_label.and_then(|l| app.get_webview(&l)) {
        return clear_data_on_webview(w, &scope).await;
    }
    if !dir.exists() {
        return Ok(());
    }
    let window = app.get_window("main").ok_or_else(|| wt_err("webtab.mainWindowNotFound", "Main window not found"))?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_label = format!("{PREFIX}clr-{ts:x}");
    let blank = Url::parse("about:blank").map_err(|e| e.to_string())?;
    let builder = WebviewBuilder::new(&tmp_label, WebviewUrl::External(blank)).data_directory(dir);
    let w = window
        .add_child(builder, LogicalPosition::new(-10000.0, -10000.0), LogicalSize::new(1.0, 1.0))
        .map_err(|e| {
            wt_err_detail(
                ErrorDetail::new("webtab.openCleanupViewFailed").param("cause", e.to_string()),
                format!("Failed to open cleanup view: {e}"),
            )
        })?;
    let _ = w.hide();
    let res = clear_data_on_webview(w.clone(), &scope).await;
    let _ = w.close();
    res
}

fn open_temp_profile_webview(app: &AppHandle, dir: PathBuf) -> WtResult<tauri::Webview> {
    let window = app
        .get_window("main")
        .ok_or_else(|| wt_err("webtab.mainWindowNotFound", "Main window not found"))?;
    let seq = NEXT_DL_ID.fetch_add(1, Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp_label = format!("{PREFIX}pck-{ts:x}-{seq}");
    let blank = Url::parse("about:blank").map_err(|e| e.to_string())?;
    let builder = WebviewBuilder::new(&tmp_label, WebviewUrl::External(blank)).data_directory(dir);
    let w = window
        .add_child(builder, LogicalPosition::new(-10000.0, -10000.0), LogicalSize::new(1.0, 1.0))
        .map_err(|e| {
            wt_err_detail(
                ErrorDetail::new("webtab.openCleanupViewFailed").param("cause", e.to_string()),
                format!("Failed to open temporary profile view: {e}"),
            )
        })?;
    let _ = w.hide();
    Ok(w)
}

#[tauri::command]
pub async fn webtab_profile_cookies_state(
    app: AppHandle,
    profile_id: String,
) -> WtResult<ProfileCookiesState> {
    let dir = profile_dir(&app, &profile_id)?;
    let has_live_webview = {
        let map = lock_or_recover(&PROFILES);
        map.iter()
            .any(|(label, pid)| pid == &profile_id && app.get_webview(label).is_some())
    };
    let mtime_ms = tauri::async_runtime::spawn_blocking(move || profile_cookies_mtime_in_dir(&dir))
        .await
        .map_err(|e| HubCallError::from(e.to_string()))?;
    Ok(ProfileCookiesState {
        mtime_ms,
        has_live_webview,
    })
}

#[tauri::command]
pub async fn webtab_profile_cookies_list(app: AppHandle, profile_id: String) -> WtResult<Vec<NativeCookie>> {
    let dir = profile_dir(&app, &profile_id)?;
    let live_label = lock_or_recover(&PROFILES)
        .iter()
        .find_map(|(k, v)| (v == &profile_id).then(|| k.clone()));
    if let Some(w) = live_label.and_then(|l| app.get_webview(&l)) {
        return list_cookies_from_webview(&w, None).await.map_err(HubCallError::from);
    }
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let w = open_temp_profile_webview(&app, dir)?;
    let res = list_cookies_from_webview(&w, None).await;
    let _ = w.close();
    res.map_err(HubCallError::from)
}

#[tauri::command]
pub async fn webtab_profile_cookies_import(
    app: AppHandle,
    profile_id: String,
    cookies: Vec<NativeCookie>,
) -> WtResult<serde_json::Value> {
    if cookies.is_empty() {
        return Ok(serde_json::json!({ "imported": 0, "skipped": 0 }));
    }
    let dir = profile_dir(&app, &profile_id)?;
    let live_label = lock_or_recover(&PROFILES)
        .iter()
        .find_map(|(k, v)| (v == &profile_id).then(|| k.clone()));
    if let Some(w) = live_label.and_then(|l| app.get_webview(&l)) {
        let (imported, skipped) = import_cookies_into_webview(w, cookies).await?;
        return Ok(serde_json::json!({ "imported": imported, "skipped": skipped }));
    }
    std::fs::create_dir_all(&dir).map_err(|e| {
        wt_err_detail(
            ErrorDetail::new("webtab.createDataDirFailed").param("cause", e.to_string()),
            format!("Failed to create web data directory: {e}"),
        )
    })?;
    let w = open_temp_profile_webview(&app, dir)?;
    let res = import_cookies_into_webview(w.clone(), cookies).await;
    // Flush WebView2's cookie manager IPC queue before closing the temporary webview.
    let _ = list_cookies_from_webview(&w, None).await;
    let _ = w.close();
    let (imported, skipped) = res?;
    Ok(serde_json::json!({ "imported": imported, "skipped": skipped }))
}

#[tauri::command]
pub async fn webtab_profile_size(app: AppHandle, profile_id: String) -> WtResult<u64> {
    let dir = profile_dir(&app, &profile_id)?;
    tauri::async_runtime::spawn_blocking(move || dir_size_bytes(&dir))
        .await
        .map_err(|e| HubCallError::from(e.to_string()))
}

#[tauri::command]
pub async fn webtab_profile_clone(app: AppHandle, src_id: String, dst_id: String) -> WtResult<()> {
    let src = profile_dir(&app, &src_id)?;
    let dst = profile_dir(&app, &dst_id)?;
    tauri::async_runtime::spawn_blocking(move || copy_dir_filtered(&src, &dst))
        .await
        .map_err(|e| e.to_string())?
        .map_err(HubCallError::from)
}

#[tauri::command]
pub async fn webtab_profile_delete(app: AppHandle, profile_id: String) -> WtResult<()> {
    let dir = profile_dir(&app, &profile_id)?;
    let labels: Vec<String> = {
        let mut map = lock_or_recover(&PROFILES);
        let list: Vec<String> = map
            .iter()
            .filter_map(|(k, v)| (v == &profile_id).then(|| k.clone()))
            .collect();
        for l in &list {
            map.remove(l);
        }
        list
    };
    if !labels.is_empty() {
        if let Some(main) = app.get_webview("main") {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let tx_slot = std::sync::Arc::new(Mutex::new(Some(tx)));
            let app2 = app.clone();
            let labels2 = labels.clone();
            if main
                .with_webview(move |_| {
                    catch_ui("webtab.profile_delete_reconcile", move || unsafe {
                        for l in &labels2 {
                            reconcile_downloads_for_label(&app2, l, true);
                        }
                        if let Some(tx) = lock_or_recover(&tx_slot).take() {
                            let _ = tx.send(());
                        }
                    });
                })
                .is_ok()
            {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(1), rx).await;
            }
        }
    }
    for l in &labels {
        lock_or_recover(&ISOLATED_LABELS).remove(l);
        lock_or_recover(&NAV_TRACKERS).remove(l);
        lock_or_recover(&INSPECT_NONCES).remove(l);
        lock_or_recover(&MEM_TARGET_STATE).remove(l);
        if let Some(w) = app.get_webview(l) {
            let _ = w.close();
        }
    }
    tauri::async_runtime::spawn_blocking(move || -> WtResult<()> {
        let mut last_err = None;
        for _ in 0..10 {
            if !dir.exists() {
                return Ok(());
            }
            match std::fs::remove_dir_all(&dir) {
                Ok(()) if !dir.exists() => return Ok(()),
                Ok(()) => last_err = None,
                Err(e) => last_err = Some(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if dir.exists() {
            return match last_err {
                Some(e) => Err(wt_err_detail(
                    ErrorDetail::new("webtab.deleteProfileDirFailedCause").param("cause", e.to_string()),
                    format!("Failed to delete native container directory: {e}"),
                )),
                None => Err(wt_err(
                    "webtab.deleteProfileDirFailed",
                    "Failed to delete native container directory",
                )),
            };
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_local_origins() {
        let app = Some("http://tauri.localhost");
        let ok = |s: &str| allowed(app, &Url::parse(s).unwrap());
        assert!(ok("https://example.com/x"));
        assert!(ok("http://localhost:3000/"));
        assert!(ok("about:blank"));
        assert!(!ok("http://tauri.localhost/index.html"));
        assert!(!ok("http://ahfs.localhost/tok/a.html"));
        assert!(!ok("https://IPC.localhost/x"));
        assert!(!ok("file:///C:/x.html"));
        assert!(!ok("javascript:alert(1)"));
        assert!(!ok("about:srcdoc"));
        assert!(!allowed(Some("http://localhost:1420"), &Url::parse("http://localhost:1420/").unwrap()));
        assert!(check_label("webtab-a1").is_ok());
        assert!(check_label("main").is_err());
        assert!(check_label("webtab-").is_err());
        assert!(check_label("webtab-a/b").is_err());
    }

    #[test]
    fn profile_id_cookie_conversion_and_clone_filter() {
        assert!(is_safe_profile_id("bp-abc_123"));
        assert!(is_safe_profile_id(&"a".repeat(96)));
        assert!(!is_safe_profile_id(&"a".repeat(97)));
        assert!(!is_safe_profile_id(""));
        assert!(!is_safe_profile_id("../escape"));
        assert!(!is_safe_profile_id("a/b"));

        let nc = NativeCookie {
            name: "sid".into(),
            value: "v1".into(),
            domain: String::new(),
            path: String::new(),
            expires: None,
            http_only: true,
            secure: false,
            same_site: Some("none".into()),
            partition_key: None,
        };
        let parsed = normalize_native_cookie_for_write(&nc, Some("https://app.example.com/login")).unwrap();
        assert_eq!(parsed.domain, "app.example.com");
        assert_eq!(parsed.path, "/");
        assert!(parsed.secure);
        assert!(parsed.http_only);
        assert_eq!(parsed.same_site, Some("None"));

        // Domain cookie preserves its leading dot verbatim (crucial for subdomain auth cookies)
        let dot_domain = NativeCookie { domain: ".example.com".into(), ..nc.clone() };
        let parsed_dot = normalize_native_cookie_for_write(&dot_domain, None).unwrap();
        assert_eq!(parsed_dot.domain, ".example.com");

        // __Host- cookies strip any leading dot and enforce Secure + Path=/
        let host_prefixed = NativeCookie {
            name: "__Host-session".into(),
            domain: ".github.com".into(),
            path: "/nested".into(),
            secure: false,
            same_site: Some("Lax".into()),
            ..nc.clone()
        };
        let parsed_host = normalize_native_cookie_for_write(&host_prefixed, None).unwrap();
        assert_eq!(parsed_host.domain, "github.com");
        assert_eq!(parsed_host.path, "/");
        assert!(parsed_host.secure);

        let mut partitioned = nc.clone();
        partitioned.partition_key = Some(serde_json::json!({ "topLevelSite": "https://parent.example" }));
        assert!(normalize_native_cookie_for_write(&partitioned, Some("https://app.example.com/login")).is_err());

        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("yi-webtab-test-{ts}"));
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(src.join("EBWebView/Default/Network")).unwrap();
        std::fs::create_dir_all(src.join("EBWebView/Default/Cache")).unwrap();
        std::fs::write(src.join("EBWebView/Default/Network/Cookies"), b"db").unwrap();
        std::fs::write(src.join("EBWebView/Default/Cache/data_0"), b"cache").unwrap();
        std::fs::write(src.join("lockfile"), b"lock").unwrap();

        assert!(profile_cookies_mtime_in_dir(&src) > 0);
        assert_eq!(profile_cookies_mtime_in_dir(&dst), 0);

        copy_dir_filtered(&src, &dst).unwrap();
        assert!(dst.join("EBWebView/Default/Network/Cookies").exists());
        assert!(!dst.join("EBWebView/Default/Cache").exists());
        assert!(!dst.join("lockfile").exists());
        let _ = std::fs::remove_dir_all(&root);

        assert!(can_clear_webtab_label(true).is_ok());
        assert!(can_clear_webtab_label(false).is_err());
        assert_eq!(strip_windows_verbatim(r"\\?\C:\foo&bar\a.exe"), r"C:\foo&bar\a.exe");
        assert_eq!(strip_windows_verbatim(r"\\?\UNC\srv\share\f.pdf"), r"\\srv\share\f.pdf");
    }

    #[test]
    fn nav_tracker_correlates_explicit_nav_and_suppresses_stale_events() {
        let mut tracker = NavTracker::default();

        // A starts loading normally without explicit seq
        assert_eq!(
            tracker.on_navigation_starting(10, "https://a.example/", false, true),
            NavAction::Emit {
                kind: "loading",
                url: Some("https://a.example/".into()),
                title: None,
                nav_seq: None,
                nav_done: false,
                ok: None,
            }
        );

        // User submits B while A is still in flight; old A events must be suppressed until B finishes
        tracker.begin_explicit(2, "https://b.example/".into());
        assert_eq!(
            tracker.on_title_changed(Some("https://a.example/"), "Stale A".into()),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_navigation_completed(10, Some("https://a.example/"), true),
            NavAction::Ignore
        );

        // Unrelated redirect of old nav cannot claim pending nav 2; matching start binds nav_id = 11
        assert_eq!(
            tracker.on_navigation_starting(10, "https://b.example/", true, true),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_navigation_starting(11, "https://b.example/", false, true),
            NavAction::Emit {
                kind: "loading",
                url: Some("https://b.example/".into()),
                title: None,
                nav_seq: Some(2),
                nav_done: false,
                ok: None,
            }
        );
        // Server redirect keeps nav_id = 11 and preserves nav_seq = 2
        assert_eq!(
            tracker.on_navigation_starting(11, "https://b.example/redirected", true, true),
            NavAction::Emit {
                kind: "loading",
                url: Some("https://b.example/redirected".into()),
                title: None,
                nav_seq: Some(2),
                nav_done: false,
                ok: None,
            }
        );
        // Late old-page title before commit is ignored; after ContentLoading(11), title updates with nav_seq = 2
        assert_eq!(
            tracker.on_title_changed(Some("https://a.example/"), "Stale A 2".into()),
            NavAction::Ignore
        );
        tracker.on_content_loading(11);
        assert_eq!(
            tracker.on_title_changed(Some("https://b.example/redirected"), "Page B".into()),
            NavAction::Emit {
                kind: "title",
                url: Some("https://b.example/redirected".into()),
                title: Some("Page B".into()),
                nav_seq: Some(2),
                nav_done: false,
                ok: None,
            }
        );
        assert_eq!(
            tracker.on_navigation_completed(10, Some("https://a.example/"), false),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_navigation_completed(11, Some("https://b.example/redirected"), true),
            NavAction::Emit {
                kind: "loaded",
                url: Some("https://b.example/redirected".into()),
                title: None,
                nav_seq: Some(2),
                nav_done: true,
                ok: Some(true),
            }
        );

        // Failing before commit must clear pending without emitting old page URL
        tracker.begin_explicit(3, "https://fail.example/".into());
        assert_eq!(
            tracker.on_navigation_starting(12, "https://fail.example/", false, true),
            NavAction::Emit {
                kind: "loading",
                url: Some("https://fail.example/".into()),
                title: None,
                nav_seq: Some(3),
                nav_done: false,
                ok: None,
            }
        );
        assert_eq!(
            tracker.on_navigation_completed(12, Some("https://b.example/redirected"), false),
            NavAction::Emit {
                kind: "loaded",
                url: None,
                title: None,
                nav_seq: Some(3),
                nav_done: true,
                ok: Some(false),
            }
        );

        // Blocking on redirect clears pending with nav_done = true
        tracker.begin_explicit(4, "https://edge.example/".into());
        let _ = tracker.on_navigation_starting(13, "https://edge.example/", false, true);
        assert_eq!(
            tracker.on_navigation_starting(13, "http://tauri.localhost/", true, false),
            NavAction::Emit {
                kind: "blocked",
                url: Some("http://tauri.localhost/".into()),
                title: None,
                nav_seq: Some(4),
                nav_done: true,
                ok: Some(false),
            }
        );

        // Post-commit client-side redirect rebinds nav_id while keeping nav_seq = 5, and superseding explicit nav drops old id
        tracker.begin_explicit(5, "https://c1.example/".into());
        let _ = tracker.on_navigation_starting(14, "https://c1.example/", false, true);
        tracker.on_content_loading(14);
        assert_eq!(
            tracker.on_navigation_starting(15, "https://c2.example/", false, true),
            NavAction::Emit {
                kind: "loading",
                url: Some("https://c2.example/".into()),
                title: None,
                nav_seq: Some(5),
                nav_done: false,
                ok: None,
            }
        );
        assert_eq!(
            tracker.on_navigation_completed(14, Some("https://c1.example/"), false),
            NavAction::Ignore
        );
        tracker.begin_explicit(6, "https://d.example/".into());
        assert_eq!(
            tracker.on_navigation_completed(15, Some("https://c2.example/"), true),
            NavAction::Ignore
        );
        let _ = tracker.on_navigation_starting(16, "https://d.example/", false, true);
        assert_eq!(
            tracker.on_navigation_completed(16, Some("https://d.example/"), true),
            NavAction::Emit {
                kind: "loaded",
                url: Some("https://d.example/".into()),
                title: None,
                nav_seq: Some(6),
                nav_done: true,
                ok: Some(true),
            }
        );
    }

    #[test]
    fn nav_tracker_handles_same_document_hash_and_superseding_link_click() {
        // ri5-0: #a -> #b same-document jump fires SourceChanged (IsNewDocument=false) instead of NavigationStarting
        let mut tracker = NavTracker::default();
        tracker.begin_explicit(2, "https://docs.example/guide#b".into());
        assert_eq!(
            tracker.on_source_changed(true, Some("https://docs.example/guide#b")),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_source_changed(false, Some("https://docs.example/guide#other")),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_source_changed(false, Some("https://docs.example/guide#b")),
            NavAction::Emit {
                kind: "loaded",
                url: Some("https://docs.example/guide#b".into()),
                title: None,
                nav_seq: Some(2),
                nav_done: true,
                ok: Some(true),
            }
        );
        assert_eq!(
            tracker.on_title_changed(Some("https://docs.example/guide#b"), "Section B".into()),
            NavAction::Emit {
                kind: "title",
                url: Some("https://docs.example/guide#b".into()),
                title: Some("Section B".into()),
                nav_seq: None,
                nav_done: false,
                ok: None,
            }
        );

        // Same-document SourceChanged must not prematurely settle a pending cross-document navigation that bound a nav_id
        tracker.begin_explicit(3, "https://slow-b.example/".into());
        assert_eq!(
            tracker.on_navigation_starting(20, "https://slow-b.example/", false, true),
            NavAction::Emit {
                kind: "loading",
                url: Some("https://slow-b.example/".into()),
                title: None,
                nav_seq: Some(3),
                nav_done: false,
                ok: None,
            }
        );
        assert_eq!(
            tracker.on_source_changed(false, Some("https://slow-b.example/")),
            NavAction::Ignore
        );

        // Older nav_id or redirect must NOT supersede uncommitted B
        assert_eq!(
            tracker.on_navigation_starting(19, "https://old.example/", false, true),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_navigation_starting(21, "https://redir.example/", true, true),
            NavAction::Ignore
        );

        // ri5-1: Before B commits, user clicks link C (new top-level nav_id = 22) -> supersedes B and binds active_nav_id = 22
        assert_eq!(
            tracker.on_navigation_starting(22, "https://clicked-c.example/", false, true),
            NavAction::Emit {
                kind: "loading",
                url: Some("https://clicked-c.example/".into()),
                title: None,
                nav_seq: Some(3),
                nav_done: true,
                ok: None,
            }
        );
        // Canceled B's NavigationCompleted is ignored; C's NavigationCompleted succeeds cleanly without nav_seq
        assert_eq!(
            tracker.on_navigation_completed(20, Some("https://old-a.example/"), false),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_navigation_completed(22, Some("https://clicked-c.example/"), true),
            NavAction::Emit {
                kind: "loaded",
                url: Some("https://clicked-c.example/".into()),
                title: None,
                nav_seq: None,
                nav_done: false,
                ok: Some(true),
            }
        );
    }

    #[test]
    fn reload_guard_and_blank_abort_settlement() {
        assert!(!should_reload_current_url(None));
        assert!(!should_reload_current_url(Some(&Url::parse("about:blank").unwrap())));
        assert!(should_reload_current_url(Some(&Url::parse("http://localhost:3000/").unwrap())));
        assert!(should_reload_current_url(Some(&Url::parse("https://app.example/dashboard").unwrap())));

        let mut tracker = NavTracker::default();
        // Initial about:blank completion before any real navigation must remain ignored
        assert_eq!(tracker.on_navigation_completed(1, Some("about:blank"), true), NavAction::Ignore);

        // Started navigation aborted before committing while Source is still about:blank must settle loading state
        let _ = tracker.on_navigation_starting(2, "https://app.example/dashboard", false, true);
        assert_eq!(
            tracker.on_navigation_completed(1, Some("about:blank"), false),
            NavAction::Ignore
        );
        assert_eq!(
            tracker.on_navigation_completed(2, Some("about:blank"), false),
            NavAction::Emit {
                kind: "loaded",
                url: None,
                title: None,
                nav_seq: None,
                nav_done: false,
                ok: Some(false),
            }
        );
    }

    #[test]
    fn process_failed_settles_pending_nav_seq_and_clears_active_nav() {
        let mut tracker = NavTracker::default();
        tracker.begin_explicit(7, "https://app.example/slow".into());
        let _ = tracker.on_navigation_starting(42, "https://app.example/slow", false, true);

        assert_eq!(
            tracker.on_process_failed("WebView2 process failed (kind=RenderProcessExited(1))".into()),
            NavAction::Emit {
                kind: "error",
                url: None,
                title: Some("WebView2 process failed (kind=RenderProcessExited(1))".into()),
                nav_seq: Some(7),
                nav_done: true,
                ok: Some(false),
            }
        );
        assert_eq!(
            tracker.on_process_failed("WebView2 process failed (kind=BrowserProcessExited(0))".into()),
            NavAction::Emit {
                kind: "error",
                url: None,
                title: Some("WebView2 process failed (kind=BrowserProcessExited(0))".into()),
                nav_seq: None,
                nav_done: true,
                ok: Some(false),
            }
        );
    }

    #[test]
    fn mem_target_state_converges_under_concurrent_hide_and_show() {
        let mut map = HashMap::new();

        // Duplicate NORMAL when already NORMAL does not dispatch
        assert!(!request_mem_target(&mut map, "webtab-1", false));

        // Fast hide(LOW) followed by show(NORMAL) before the UI callback executes:
        // show coalesces into desired_low = false, so UI skips the stale LOW transition completely
        assert!(request_mem_target(&mut map, "webtab-1", true));
        assert!(!request_mem_target(&mut map, "webtab-1", false));
        assert_eq!(take_mem_target_on_ui(&mut map, "webtab-1"), None);
        assert_eq!(map["webtab-1"], MemTargetState { desired_low: false, applied_low: false, in_flight: false });

        // Hide(LOW) applied on UI thread, then concurrent show(NORMAL) dispatches a second UI update
        assert!(request_mem_target(&mut map, "webtab-1", true));
        assert_eq!(take_mem_target_on_ui(&mut map, "webtab-1"), Some(true));
        assert_eq!(map["webtab-1"], MemTargetState { desired_low: true, applied_low: true, in_flight: false });
        assert!(!request_mem_target(&mut map, "webtab-1", true));

        assert!(request_mem_target(&mut map, "webtab-1", false));
        assert_eq!(take_mem_target_on_ui(&mut map, "webtab-1"), Some(false));
        assert_eq!(map["webtab-1"], MemTargetState { desired_low: false, applied_low: false, in_flight: false });

        // Failed dispatch clears in_flight so subsequent attempts can retry
        assert!(request_mem_target(&mut map, "webtab-1", true));
        clear_mem_target_in_flight(&mut map, "webtab-1");
        assert!(request_mem_target(&mut map, "webtab-1", true));

        // Removing the label before UI executes (e.g. webtab_close / webtab_profile_delete) is a no-op
        map.remove("webtab-1");
        assert_eq!(take_mem_target_on_ui(&mut map, "webtab-1"), None);
    }

    #[test]
    fn normalize_shell_path_and_reveal_fallback_parent() {
        assert_eq!(
            normalize_windows_shell_path(r"\\?\C:\Users\windows\Downloads\a.zip"),
            r"C:\Users\windows\Downloads\a.zip"
        );
        assert_eq!(
            normalize_windows_shell_path("C:/Users/windows/Downloads/a.zip"),
            r"C:\Users\windows\Downloads\a.zip"
        );
        assert_eq!(
            normalize_windows_shell_path(r"\\?\UNC\srv\share\dir/a.zip"),
            r"\\srv\share\dir\a.zip"
        );

        assert_eq!(
            windows_reveal_fallback_parent(r"C:\Users\windows\Downloads\a.zip").as_deref(),
            Some(r"C:\Users\windows\Downloads")
        );
        assert_eq!(windows_reveal_fallback_parent(r"D:\a.zip").as_deref(), Some(r"D:\"));
        assert_eq!(windows_reveal_fallback_parent(r"D:\"), None);
        assert_eq!(
            windows_reveal_fallback_parent(r"\\srv\share\dir\a.zip").as_deref(),
            Some(r"\\srv\share\dir")
        );
        assert_eq!(windows_reveal_fallback_parent(r"\\srv\share"), None);
    }
}
