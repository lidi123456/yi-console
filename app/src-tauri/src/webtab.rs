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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use serde::{Deserialize, Serialize};
use tauri::webview::cookie::{time::OffsetDateTime, Cookie, Expiration, SameSite};
use tauri::webview::{DownloadEvent, NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Rect, Url, WebviewBuilder, WebviewUrl};

const PREFIX: &str = "webtab-";

/// Maps active child webview labels to their container profile id so cleanup and deletion know which views belong to a container.
static PROFILES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn is_safe_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn profile_dir(app: &AppHandle, profile_id: &str) -> Result<PathBuf, String> {
    if !is_safe_profile_id(profile_id) {
        return Err("容器 ID 无效".into());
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

fn same_site_to_str(s: SameSite) -> &'static str {
    match s {
        SameSite::Strict => "Strict",
        SameSite::Lax => "Lax",
        SameSite::None => "None",
    }
}

fn parse_same_site(s: Option<&str>) -> Option<SameSite> {
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("strict") => Some(SameSite::Strict),
        Some("lax") => Some(SameSite::Lax),
        Some("none") => Some(SameSite::None),
        _ => None,
    }
}

fn to_native_cookie(c: Cookie<'static>) -> NativeCookie {
    let expires = c
        .expires_datetime()
        .map(|dt| dt.unix_timestamp() as f64)
        .filter(|t| *t > 0.0);
    NativeCookie {
        name: c.name().to_string(),
        value: c.value().to_string(),
        domain: c.domain().unwrap_or("").to_string(),
        path: c.path().filter(|p| !p.is_empty()).unwrap_or("/").to_string(),
        expires,
        http_only: c.http_only().unwrap_or(false),
        secure: c.secure().unwrap_or(false),
        same_site: c.same_site().map(|s| same_site_to_str(s).to_string()),
        partition_key: None,
    }
}

fn from_native_cookie(c: &NativeCookie, fallback_url: Option<&str>) -> Result<Cookie<'static>, String> {
    if c.partition_key.is_some() {
        return Err("WebView2 暂不支持写入分区 Cookie".into());
    }
    if c.name.trim().is_empty() {
        return Err("Cookie 名称不能为空".into());
    }
    let domain = {
        let d = c.domain.trim();
        if !d.is_empty() {
            d.to_string()
        } else if let Some(host) = fallback_url
            .and_then(|u| Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_string))
        {
            host
        } else {
            return Err(format!("Cookie {} 缺少 domain 或有效网址", c.name));
        }
    };
    let path = if c.path.trim().is_empty() { "/".to_string() } else { c.path.trim().to_string() };
    let same_site = parse_same_site(c.same_site.as_deref());
    // WebView2 requires Secure when SameSite=None
    let secure = c.secure || same_site == Some(SameSite::None);
    let mut builder = Cookie::build((c.name.clone(), c.value.clone()))
        .domain(domain)
        .path(path)
        .http_only(c.http_only)
        .secure(secure);
    if let Some(ss) = same_site {
        builder = builder.same_site(ss);
    }
    if let Some(exp) = c.expires.filter(|t| *t > 0.0) {
        if let Ok(dt) = OffsetDateTime::from_unix_timestamp(exp as i64) {
            builder = builder.expires(Expiration::DateTime(dt));
        }
    }
    Ok(builder.build())
}

#[derive(Deserialize)]
pub struct Bounds {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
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
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
}

fn emit(app: &AppHandle, label: &str, kind: &'static str, url: Option<String>, title: Option<String>) {
    let _ = app.emit_to("main", "webtab", Ev {
        label: label.to_string(),
        kind,
        url,
        title,
        path: None,
        name: None,
        size: None,
        ok: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_download(
    app: &AppHandle,
    label: &str,
    kind: &'static str,
    url: Option<String>,
    path: Option<String>,
    name: Option<String>,
    size: Option<u64>,
    ok: Option<bool>,
) {
    let _ = app.emit_to("main", "webtab", Ev {
        label: label.to_string(),
        kind,
        url,
        title: None,
        path,
        name,
        size,
        ok,
    });
}

fn check_label(l: &str) -> Result<(), String> {
    let id = l.strip_prefix(PREFIX).ok_or("标签页名称无效")?;
    if id.is_empty() || id.len() > 40 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("标签页名称无效".into());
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

fn parse(app: &AppHandle, url: &str) -> Result<Url, String> {
    let u = Url::parse(url).map_err(|_| "地址无效".to_string())?;
    if !matches!(u.scheme(), "http" | "https") || !allowed(app_origin(app).as_deref(), &u) {
        return Err("这个地址不能在这里打开".into());
    }
    Ok(u)
}

fn rect(b: &Bounds) -> Rect {
    Rect {
        position: LogicalPosition::new(b.x, b.y).into(),
        size: LogicalSize::new(b.w.max(1.0), b.h.max(1.0)).into(),
    }
}

/// Create the child webview (async: building a webview from a sync command deadlocks on Windows)
#[tauri::command]
pub async fn webtab_open(
    app: AppHandle,
    label: String,
    url: String,
    bounds: Bounds,
    profile_id: Option<String>,
) -> Result<(), String> {
    check_label(&label)?;
    let u = parse(&app, &url)?;
    let clean_pid = profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(w) = app.get_webview(&label) {
        w.navigate(u).map_err(|e| e.to_string())?;
        return w.set_bounds(rect(&bounds)).map_err(|e| e.to_string());
    }
    let window = app.get_window("main").ok_or("找不到主窗口")?;
    let origin = app_origin(&app);
    let (a1, a2, a3, a4) = (app.clone(), app.clone(), app.clone(), app.clone());
    let (l1, l2, l3, l4) = (label.clone(), label.clone(), label.clone(), label.clone());
    let mut builder = WebviewBuilder::new(&label, WebviewUrl::External(u))
        .on_navigation(move |u| {
            let ok = allowed(origin.as_deref(), u);
            if !ok {
                emit(&a1, &l1, "blocked", Some(u.to_string()), None);
            }
            ok
        })
        // Links with target=_blank and window.open become new tabs in the panel
        .on_new_window(move |u, _| {
            emit(&a2, &l2, "newWindow", Some(u.to_string()), None);
            NewWindowResponse::Deny
        })
        .on_page_load(move |_, p| {
            let kind = match p.event() {
                PageLoadEvent::Started => "loading",
                PageLoadEvent::Finished => "loaded",
            };
            emit(&a3, &l3, kind, Some(p.url().to_string()), None);
        })
        // Also the only signal for SPA route changes (pushState fires no page load)
        .on_document_title_changed(move |w, t| emit(&a4, &l4, "title", w.url().ok().map(|u| u.to_string()), Some(t)));
    if let Some(ref pid) = clean_pid {
        let dir = profile_dir(&app, pid)?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建浏览器容器目录失败: {e}"))?;
        let a5 = app.clone();
        let l5 = label.clone();
        builder = builder.data_directory(dir).on_download(move |_, ev| match ev {
            DownloadEvent::Requested { url, destination } => {
                let p_str = destination.to_string_lossy().into_owned();
                let name = destination
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "download".to_string());
                emit_download(&a5, &l5, "downloadStart", Some(url.to_string()), Some(p_str), Some(name), None, None);
                true
            }
            DownloadEvent::Finished { url, path, success } => {
                let size = path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
                let name = path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
                let p_str = path.map(|p| p.to_string_lossy().into_owned());
                emit_download(&a5, &l5, "downloadDone", Some(url.to_string()), p_str, name, size, Some(success));
                true
            }
            _ => true,
        });
    }
    let webview = window
        .add_child(builder, LogicalPosition::new(bounds.x, bounds.y), LogicalSize::new(bounds.w.max(1.0), bounds.h.max(1.0)))
        .map_err(|e| format!("打开网页失败: {e}"))?;
    if let Some(pid) = clean_pid {
        PROFILES.lock().unwrap().insert(label, pid);
        let _ = webview.with_webview(|pw| unsafe {
            if let Ok(core) = pw.controller().CoreWebView2() {
                if let Ok(settings) = core.Settings() {
                    let _ = settings.SetAreDevToolsEnabled(true);
                }
            }
        });
    }
    Ok(())
}

#[tauri::command]
pub async fn webtab_open_devtools(app: AppHandle, label: String) -> Result<(), String> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    w.with_webview(|pw| unsafe {
        if let Ok(core) = pw.controller().CoreWebView2() {
            if let Ok(settings) = core.Settings() {
                let _ = settings.SetAreDevToolsEnabled(true);
            }
            let _ = core.OpenDevToolsWindow();
        }
    })
    .map_err(|e| e.to_string())
}

/// Move / resize, show or hide, and cut `holes` (logical px, relative to the view) out of it
#[tauri::command]
pub async fn webtab_bounds(app: AppHandle, label: String, bounds: Bounds, visible: bool, holes: Option<Vec<Bounds>>) -> Result<(), String> {
    check_label(&label)?;
    let Some(w) = app.get_webview(&label) else { return Ok(()) };
    if visible {
        w.set_bounds(rect(&bounds)).map_err(|e| e.to_string())?;
        let scale = w.window().scale_factor().unwrap_or(1.0);
        set_holes(&w, &bounds, holes.unwrap_or_default(), scale);
        w.show().map_err(|e| e.to_string())
    } else {
        w.hide().map_err(|e| e.to_string())
    }
}

/// The view's window region: everything but the holes (no region at all without holes)
fn set_holes(w: &tauri::Webview, b: &Bounds, holes: Vec<Bounds>, scale: f64) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, RGN_DIFF};
    let px = move |v: f64| (v * scale).round() as i32;
    let (bw, bh) = (px(b.w), px(b.h));
    let _ = w.with_webview(move |pw| unsafe {
        let mut hwnd = HWND::default();
        if pw.controller().ParentWindow(&mut hwnd).is_err() || hwnd.is_invalid() {
            return;
        }
        if holes.is_empty() {
            SetWindowRgn(hwnd, None, true);
            return;
        }
        let rgn = CreateRectRgn(0, 0, bw, bh);
        for h in &holes {
            let cut = CreateRectRgn(px(h.x).max(0), px(h.y).max(0), px(h.x + h.w).min(bw), px(h.y + h.h).min(bh));
            CombineRgn(Some(rgn), Some(rgn), Some(cut), RGN_DIFF);
            let _ = DeleteObject(cut.into());
        }
        // The system owns the region from here on
        SetWindowRgn(hwnd, Some(rgn), true);
    });
}

/// JPEG of the page as a data URL, shown in place of the view while a modal covers it
#[tauri::command]
pub async fn webtab_capture(app: AppHandle, label: String) -> Result<String, String> {
    use base64::Engine;
    use webview2_com::CapturePreviewCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG;
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};

    check_label(&label)?;
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<Vec<u8>, String>>();
    w.with_webview(move |pw| unsafe {
        let start = || -> windows::core::Result<()> {
            let core = pw.controller().CoreWebView2()?;
            let stream: IStream = CreateStreamOnHGlobal(Default::default(), true)?;
            let s2 = stream.clone();
            let handler = CapturePreviewCompletedHandler::create(Box::new(move |r| {
                let read = || -> windows::core::Result<Vec<u8>> {
                    r?;
                    let mut st = STATSTG::default();
                    s2.Stat(&mut st, STATFLAG_NONAME)?;
                    s2.Seek(0, STREAM_SEEK_SET, None)?;
                    let mut buf = vec![0u8; st.cbSize as usize];
                    let mut got = 0u32;
                    s2.Read(buf.as_mut_ptr() as _, buf.len() as u32, Some(&mut got)).ok()?;
                    buf.truncate(got as usize);
                    Ok(buf)
                };
                let _ = tx.send(read().map_err(|e| e.to_string()));
                Ok(())
            }));
            core.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG, &stream, &handler)
        };
        if let Err(e) = start() {
            eprintln!("webtab capture: {e}");
        }
    })
    .map_err(|e| e.to_string())?;
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .map_err(|_| "截图超时".to_string())?
        .map_err(|_| "截图失败".to_string())??;
    Ok(format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// back / forward / reload / go (with url) / focus
#[tauri::command]
pub async fn webtab_nav(app: AppHandle, label: String, action: String, url: Option<String>) -> Result<(), String> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    let r = match action.as_str() {
        "back" => w.eval("history.back()"),
        "forward" => w.eval("history.forward()"),
        "reload" => w.reload(),
        "focus" => w.set_focus(),
        "go" => w.navigate(parse(&app, url.as_deref().unwrap_or(""))?),
        _ => return Err("未知操作".into()),
    };
    r.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn webtab_close(app: AppHandle, label: String) -> Result<(), String> {
    check_label(&label)?;
    PROFILES.lock().unwrap().remove(&label);
    if let Some(w) = app.get_webview(&label) {
        w.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Close every web tab webview: the frontend calls this when it (re)loads, so tabs of a previous page don't linger
#[tauri::command]
pub async fn webtab_reset(app: AppHandle) {
    PROFILES.lock().unwrap().clear();
    for (label, w) in app.webviews() {
        if label.starts_with(PREFIX) {
            let _ = w.close();
        }
    }
}

#[tauri::command]
pub async fn webtab_cookies_list(
    app: AppHandle,
    label: String,
    url: Option<String>,
    all: bool,
) -> Result<Vec<NativeCookie>, String> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    let target_url = if all {
        None
    } else {
        let raw = url.as_deref().map(str::trim).filter(|s| !s.is_empty());
        match raw {
            Some(s) => Some(Url::parse(s).map_err(|_| "地址无效".to_string())?),
            None => w.url().ok().filter(|u| matches!(u.scheme(), "http" | "https")),
        }
    };
    let list = tauri::async_runtime::spawn_blocking(move || -> Result<Vec<Cookie<'static>>, String> {
        if let Some(u) = target_url {
            w.cookies_for_url(u).map_err(|e| e.to_string())
        } else {
            w.cookies().map_err(|e| e.to_string())
        }
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(list.into_iter().map(to_native_cookie).collect())
}

#[tauri::command]
pub async fn webtab_cookies_set(
    app: AppHandle,
    label: String,
    cookie: NativeCookie,
    url: Option<String>,
) -> Result<(), String> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    let fallback = url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| w.url().ok().map(|u| u.to_string()));
    let c = from_native_cookie(&cookie, fallback.as_deref())?;
    tauri::async_runtime::spawn_blocking(move || w.set_cookie(c).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn webtab_cookies_import(
    app: AppHandle,
    label: String,
    cookies: Vec<NativeCookie>,
) -> Result<serde_json::Value, String> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    tauri::async_runtime::spawn_blocking(move || {
        let mut imported = 0usize;
        let mut skipped = 0usize;
        for c in &cookies {
            if c.partition_key.is_some() || c.expires.is_some_and(|t| t > 0.0 && t < now) {
                skipped += 1;
                continue;
            }
            match from_native_cookie(c, None) {
                Ok(parsed) => {
                    if w.set_cookie(parsed).is_ok() {
                        imported += 1;
                    } else {
                        skipped += 1;
                    }
                }
                Err(_) => skipped += 1,
            }
        }
        serde_json::json!({ "imported": imported, "skipped": skipped })
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn webtab_cookies_delete(
    app: AppHandle,
    label: String,
    name: String,
    domain: String,
    path: String,
) -> Result<(), String> {
    check_label(&label)?;
    if name.trim().is_empty() {
        return Err("缺少 Cookie 名称".into());
    }
    if domain.trim().is_empty() {
        return Err("缺少 Cookie domain".into());
    }
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    let p = if path.trim().is_empty() { "/".to_string() } else { path.trim().to_string() };
    let c = Cookie::build((name, String::new()))
        .domain(domain.trim().to_string())
        .path(p)
        .build();
    tauri::async_runtime::spawn_blocking(move || w.delete_cookie(c).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

async fn clear_data_on_webview(w: tauri::Webview, scope: &str) -> Result<(), String> {
    use webview2_com::ClearBrowsingDataCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Profile2, ICoreWebView2_13, COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
    };
    use windows::core::Interface;

    match scope {
        "all" => tauri::async_runtime::spawn_blocking(move || w.clear_all_browsing_data().map_err(|e| e.to_string()))
            .await
            .map_err(|e| e.to_string())?,
        "cookies" => tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
            let list = w.cookies().map_err(|e| e.to_string())?;
            for c in list {
                let _ = w.delete_cookie(c);
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?,
        "cache" => {
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
            let tx_err = std::sync::Arc::new(Mutex::new(Some(tx)));
            let tx_cb = tx_err.clone();
            w.with_webview(move |pw| unsafe {
                let start = || -> windows::core::Result<()> {
                    let core = pw.controller().CoreWebView2()?;
                    let profile = core.cast::<ICoreWebView2_13>()?.Profile()?.cast::<ICoreWebView2Profile2>()?;
                    let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |r| {
                        if let Some(tx) = tx_cb.lock().unwrap().take() {
                            let _ = tx.send(r.map_err(|e| e.to_string()));
                        }
                        Ok(())
                    }));
                    profile.ClearBrowsingData(COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE, &handler)
                };
                if let Err(e) = start() {
                    if let Some(tx) = tx_err.lock().unwrap().take() {
                        let _ = tx.send(Err(e.to_string()));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
            tokio::time::timeout(std::time::Duration::from_secs(3), rx)
                .await
                .map_err(|_| "清理缓存超时".to_string())?
                .map_err(|_| "清理缓存失败".to_string())?
        }
        _ => Err("未知的清理范围".into()),
    }
}

#[tauri::command]
pub async fn webtab_clear_data(app: AppHandle, label: String, scope: String) -> Result<(), String> {
    check_label(&label)?;
    let w = app.get_webview(&label).ok_or("网页已关闭")?;
    clear_data_on_webview(w, &scope).await
}

#[tauri::command]
pub async fn webtab_clear_profile_data(app: AppHandle, profile_id: String, scope: String) -> Result<(), String> {
    if !matches!(scope.as_str(), "all" | "cookies" | "cache") {
        return Err("未知的清理范围".into());
    }
    let dir = profile_dir(&app, &profile_id)?;
    let live_label = PROFILES
        .lock()
        .unwrap()
        .iter()
        .find_map(|(k, v)| (v == &profile_id).then(|| k.clone()));
    if let Some(w) = live_label.and_then(|l| app.get_webview(&l)) {
        return clear_data_on_webview(w, &scope).await;
    }
    if !dir.exists() {
        return Ok(());
    }
    let window = app.get_window("main").ok_or("找不到主窗口")?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_label = format!("{PREFIX}clr-{ts:x}");
    let blank = Url::parse("about:blank").map_err(|e| e.to_string())?;
    let builder = WebviewBuilder::new(&tmp_label, WebviewUrl::External(blank)).data_directory(dir);
    let w = window
        .add_child(builder, LogicalPosition::new(-10000.0, -10000.0), LogicalSize::new(1.0, 1.0))
        .map_err(|e| format!("打开清理视图失败: {e}"))?;
    let _ = w.hide();
    let res = clear_data_on_webview(w.clone(), &scope).await;
    let _ = w.close();
    res
}

#[tauri::command]
pub async fn webtab_profile_size(app: AppHandle, profile_id: String) -> Result<u64, String> {
    let dir = profile_dir(&app, &profile_id)?;
    tauri::async_runtime::spawn_blocking(move || dir_size_bytes(&dir))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn webtab_profile_clone(app: AppHandle, src_id: String, dst_id: String) -> Result<(), String> {
    let src = profile_dir(&app, &src_id)?;
    let dst = profile_dir(&app, &dst_id)?;
    tauri::async_runtime::spawn_blocking(move || copy_dir_filtered(&src, &dst))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn webtab_profile_delete(app: AppHandle, profile_id: String) -> Result<(), String> {
    let dir = profile_dir(&app, &profile_id)?;
    let labels: Vec<String> = {
        let mut map = PROFILES.lock().unwrap();
        let list: Vec<String> = map
            .iter()
            .filter_map(|(k, v)| (v == &profile_id).then(|| k.clone()))
            .collect();
        for l in &list {
            map.remove(l);
        }
        list
    };
    for l in labels {
        if let Some(w) = app.get_webview(&l) {
            let _ = w.close();
        }
    }
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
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
            let detail = last_err.map(|e| format!(": {e}")).unwrap_or_default();
            return Err(format!("删除原生容器目录失败{detail}"));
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
        let parsed = from_native_cookie(&nc, Some("https://app.example.com/login")).unwrap();
        assert_eq!(parsed.domain(), Some("app.example.com"));
        assert_eq!(parsed.path(), Some("/"));
        assert_eq!(parsed.secure(), Some(true));
        assert_eq!(parsed.http_only(), Some(true));
        assert_eq!(parsed.same_site(), Some(SameSite::None));
        let mut partitioned = nc.clone();
        partitioned.partition_key = Some(serde_json::json!({ "topLevelSite": "https://parent.example" }));
        assert!(from_native_cookie(&partitioned, Some("https://app.example.com/login")).is_err());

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

        copy_dir_filtered(&src, &dst).unwrap();
        assert!(dst.join("EBWebView/Default/Network/Cookies").exists());
        assert!(!dst.join("EBWebView/Default/Cache").exists());
        assert!(!dst.join("lockfile").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
