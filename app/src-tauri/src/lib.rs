//! Tauri shell: the frontend calls ClientHub through `hub_call`, and ClientHub events are pushed to the frontend as `hub-event`.
//! Browser mode (yi-web) goes through the same ClientHub.call, so both behave the same.

#[cfg(target_os = "android")]
mod android_bg;
mod clipfiles;
mod desktop_power;
mod diagnostics;
mod dropfiles;
mod hub_events;
#[cfg(desktop)]
mod updater;
#[cfg(windows)]
mod webtab;

/// Native web tabs need multiple webviews per window (tauri `unstable`), enabled only on Windows so far;
/// elsewhere the frontend keeps the iframe (`NATIVE_WEB` in NativeWeb.tsx) and these commands are never called
#[cfg(not(windows))]
mod webtab {
    #[derive(serde::Deserialize)]
    pub struct Bounds {}
    #[derive(serde::Serialize, serde::Deserialize)]
    pub struct NativeCookie {}
    fn unsupported() -> crate::HubCallError {
        crate::HubCallError::coded(
            "webtab.unsupportedPlatform",
            "Native web tabs are not supported on this platform",
        )
    }
    #[tauri::command]
    pub async fn webtab_open(
        label: String,
        url: String,
        bounds: Bounds,
        profile_id: Option<String>,
        nav_seq: Option<u64>,
        cookies: Option<Vec<NativeCookie>>,
    ) -> Result<serde_json::Value, crate::HubCallError> {
        let _ = (label, url, bounds, profile_id, nav_seq, cookies);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_bounds(label: String, bounds: Bounds, visible: bool, holes: Option<Vec<Bounds>>, low_memory: Option<bool>) -> Result<(), crate::HubCallError> {
        let _ = (label, bounds, visible, holes, low_memory);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_nav(label: String, action: String, url: Option<String>, nav_seq: Option<u64>) -> Result<(), crate::HubCallError> {
        let _ = (label, action, url, nav_seq);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_close(label: String) -> Result<(), crate::HubCallError> {
        let _ = label;
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_reset() {}
    #[tauri::command]
    pub async fn webtab_capture(label: String) -> Result<String, crate::HubCallError> {
        let _ = label;
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_toggle_inspect(label: String, enabled: bool) -> Result<bool, crate::HubCallError> {
        let _ = (label, enabled);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_cookies_list(label: String, url: Option<String>, all: bool) -> Result<Vec<NativeCookie>, crate::HubCallError> {
        let _ = (label, url, all);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_cookies_set(label: String, cookie: NativeCookie, url: Option<String>) -> Result<(), crate::HubCallError> {
        let _ = (label, cookie, url);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_cookies_import(label: String, cookies: Vec<NativeCookie>) -> Result<serde_json::Value, crate::HubCallError> {
        let _ = (label, cookies);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_cookies_delete(label: String, name: String, domain: String, path: String) -> Result<(), crate::HubCallError> {
        let _ = (label, name, domain, path);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_clear_data(label: String, scope: String) -> Result<(), crate::HubCallError> {
        let _ = (label, scope);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_clear_profile_data(profile_id: String, scope: String) -> Result<(), crate::HubCallError> {
        let _ = (profile_id, scope);
        Err(unsupported())
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ProfileCookiesState {
        pub mtime_ms: u64,
        pub has_live_webview: bool,
    }
    #[tauri::command]
    pub async fn webtab_profile_cookies_state(profile_id: String) -> Result<ProfileCookiesState, crate::HubCallError> {
        let _ = profile_id;
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_profile_cookies_list(profile_id: String) -> Result<Vec<NativeCookie>, crate::HubCallError> {
        let _ = profile_id;
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_profile_cookies_import(profile_id: String, cookies: Vec<NativeCookie>) -> Result<serde_json::Value, crate::HubCallError> {
        let _ = (profile_id, cookies);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_open_devtools(label: String) -> Result<(), crate::HubCallError> {
        let _ = label;
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_set_zoom(label: String, zoom: f64) -> Result<(), crate::HubCallError> {
        let _ = (label, zoom);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_downloads_dir() -> Result<String, crate::HubCallError> {
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_open_path(path: String, reveal: bool) -> Result<(), crate::HubCallError> {
        let _ = (path, reveal);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_cancel_download(label: String, download_id: String) -> Result<(), crate::HubCallError> {
        let _ = (label, download_id);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_profile_size(profile_id: String) -> Result<u64, crate::HubCallError> {
        let _ = profile_id;
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_profile_clone(src_id: String, dst_id: String) -> Result<(), crate::HubCallError> {
        let _ = (src_id, dst_id);
        Err(unsupported())
    }
    #[tauri::command]
    pub async fn webtab_profile_delete(profile_id: String) -> Result<(), crate::HubCallError> {
        let _ = profile_id;
        Err(unsupported())
    }
}

/// No tauri-plugin-updater on mobile: Android updates itself in MainActivity.kt (YiConsoleAndroid.update*), these only keep the handler list the same
#[cfg(mobile)]
mod updater {
    #[tauri::command]
    pub async fn update_check() -> Result<serde_json::Value, crate::HubCallError> {
        Err(crate::HubCallError::coded("updater.mobileUnsupported", "Not supported on mobile"))
    }
    #[tauri::command]
    pub async fn update_download() -> Result<(), crate::HubCallError> {
        Err(crate::HubCallError::coded("updater.mobileUnsupported", "Not supported on mobile"))
    }
    #[tauri::command]
    pub async fn update_install() -> Result<(), crate::HubCallError> {
        Err(crate::HubCallError::coded("updater.mobileUnsupported", "Not supported on mobile"))
    }
}

use std::sync::Arc;

use yi_client::ClientHub;
use serde_json::Value;
use tauri::{Manager, State};

#[derive(Clone)]
enum HubBackend {
    #[cfg_attr(target_os = "android", allow(dead_code))]
    Local(Arc<ClientHub>),
    #[cfg(target_os = "android")]
    Proxy(Arc<yi_client::ipc_bridge::HubProxy>),
}

impl HubBackend {
    async fn call_raw(&self, cmd: &str, args: Value) -> Result<String, HubCallError> {
        let res = match self {
            Self::Local(h) => h.call_raw(cmd, args).await,
            #[cfg(target_os = "android")]
            Self::Proxy(p) => p
                .call(cmd, args)
                .await
                .and_then(|v| Ok(serde_json::to_string(&v)?)),
        };
        res.map_err(|e| HubCallError {
            message: format!("{e:#}"),
            code: yi_client::error_code(&e),
            detail: yi_client::error_detail(&e),
        })
    }

    async fn serve_preview_range(
        &self,
        path: &str,
        range: Option<&str>,
        head_only: bool,
    ) -> Result<yi_client::preview::PreviewResponse, String> {
        let res = match self {
            Self::Local(h) => h.serve_preview_range(path, range, head_only).await,
            #[cfg(target_os = "android")]
            Self::Proxy(p) => p.serve_preview_range(path, range, head_only).await,
        };
        res.map_err(|e| format!("{e:#}"))
    }
}

struct Hub(HubBackend);

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HubCallError {
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<yi_client::ErrorDetail>,
}

impl HubCallError {
    #[allow(dead_code)]
    pub(crate) fn coded(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            detail: Some(yi_client::ErrorDetail::new(key)),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn with_detail(detail: yi_client::ErrorDetail, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            detail: Some(detail),
        }
    }
}

impl From<String> for HubCallError {
    fn from(message: String) -> Self {
        Self {
            message,
            code: None,
            detail: None,
        }
    }
}

#[tauri::command]
async fn hub_call(
    hub: State<'_, Hub>,
    cmd: String,
    args: Value,
) -> Result<tauri::ipc::Response, HubCallError> {
    let hub = hub.0.clone();
    Ok(tauri::ipc::Response::new(hub.call_raw(&cmd, args).await?))
}

/// Open the native OS folder picker (used to mount local Markdown / Obsidian vaults); returns null on cancel
#[tauri::command]
async fn pick_folder(app: tauri::AppHandle, window: tauri::WebviewWindow) -> Result<Option<String>, HubCallError> {
    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        let picked = tauri::async_runtime::spawn_blocking(move || -> Result<Option<String>, HubCallError> {
            let Some(path) = app.dialog().file().set_parent(&window).blocking_pick_folder() else {
                return Ok(None);
            };
            let path = path.into_path().map_err(|e| HubCallError::from(format!("{e}")))?;
            Ok(Some(path.to_string_lossy().to_string()))
        })
        .await
        .map_err(|e| HubCallError::from(format!("{e}")))??;
        Ok(picked)
    }
    #[cfg(mobile)]
    {
        let _ = (app, window);
        Ok(None)
    }
}

/// Open the native OS multi-file picker so local desktop sessions (notably macOS WKWebView) can attach
/// original disk paths directly instead of uploading copies; returns an empty list on cancel.
#[tauri::command]
async fn pick_files(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    image_only: Option<bool>,
) -> Result<Vec<String>, HubCallError> {
    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        let picked = tauri::async_runtime::spawn_blocking(move || -> Result<Vec<String>, HubCallError> {
            let mut dlg = app.dialog().file().set_parent(&window);
            if image_only.unwrap_or(false) {
                dlg = dlg.add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"]);
            }
            let Some(paths) = dlg.blocking_pick_files() else {
                return Ok(vec![]);
            };
            let mut out = Vec::with_capacity(paths.len());
            for fp in paths {
                let p = fp.into_path().map_err(|e| HubCallError::from(format!("{e}")))?;
                out.push(p.to_string_lossy().to_string());
            }
            Ok(out)
        })
        .await
        .map_err(|e| HubCallError::from(format!("{e}")))??;
        Ok(picked)
    }
    #[cfg(mobile)]
    {
        let _ = (app, window, image_only);
        Ok(vec![])
    }
}

/// Show the system "Save as" dialog and write the base64 content to the chosen location; returns false if the user cancels
#[tauri::command]
async fn save_file(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    name: String,
    data: String,
) -> Result<bool, HubCallError> {
    #[cfg(desktop)]
    {
        use base64::Engine;
        use tauri_plugin_dialog::DialogExt;
        let bytes = tauri::async_runtime::spawn_blocking(move || {
            base64::engine::general_purpose::STANDARD.decode(data).map_err(|e| {
                HubCallError::with_detail(
                    yi_client::ErrorDetail::new("common.invalidData").param("cause", e.to_string()),
                    format!("Invalid data: {e}"),
                )
            })
        })
        .await
        .map_err(|e| {
            HubCallError::with_detail(
                yi_client::ErrorDetail::new("common.saveFailed").param("cause", e.to_string()),
                format!("Failed to save: {e}"),
            )
        })??;
        let saved = tauri::async_runtime::spawn_blocking(move || -> Result<bool, HubCallError> {
            let mut dlg = app.dialog().file().set_parent(&window).set_file_name(&name);
            if let Some(ext) = std::path::Path::new(&name).extension().and_then(|e| e.to_str()) {
                if !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                    dlg = dlg.add_filter(ext.to_uppercase(), &[ext]);
                }
            }
            let Some(path) = dlg.blocking_save_file() else {
                return Ok(false);
            };
            let path = path.into_path().map_err(|e| HubCallError::from(format!("{e}")))?;
            std::fs::write(&path, bytes).map_err(|e| {
                HubCallError::with_detail(
                    yi_client::ErrorDetail::new("common.saveFailed").param("cause", e.to_string()),
                    format!("Failed to save: {e}"),
                )
            })?;
            Ok(true)
        })
        .await
        .map_err(|e| {
            HubCallError::with_detail(
                yi_client::ErrorDetail::new("common.saveFailed").param("cause", e.to_string()),
                format!("Failed to save: {e}"),
            )
        })??;
        Ok(saved)
    }
    #[cfg(mobile)]
    {
        let _ = (app, window, name, data);
        Err(HubCallError::coded(
            "common.saveAsMobileUnsupported",
            "Save As is not yet supported on mobile",
        ))
    }
}

/// Set to true when the user explicitly requests quitting (Cmd+Q / tray Quit) so macOS CloseRequested does not hide instead.
#[cfg(desktop)]
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(desktop)]
pub(crate) fn mark_quitting() {
    QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Hide the main window instead of destroying it (used on macOS when Cmd+W has no internal tab left to close).
#[tauri::command]
async fn hide_main_window(app: tauri::AppHandle) {
    #[cfg(desktop)]
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    #[cfg(mobile)]
    let _ = app;
}

/// Install a macOS native application menu that keeps standard Edit shortcuts (Cmd+C/V/X/A/Z) working,
/// routes Cmd+W to the frontend so internal File/Notes/Browser tabs close before hiding the window,
/// and marks explicit Cmd+Q quits cleanly.
#[cfg(target_os = "macos")]
fn setup_macos_menu(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{
        AboutMetadata, Menu, MenuItemBuilder, PredefinedMenuItem, Submenu, HELP_SUBMENU_ID, WINDOW_SUBMENU_ID,
    };
    let handle = app.handle();
    let pkg = app.package_info();
    let cfg = app.config();
    let about = AboutMetadata {
        name: Some(pkg.name.clone()),
        version: Some(pkg.version.to_string()),
        copyright: cfg.bundle.copyright.clone(),
        authors: cfg.bundle.publisher.clone().map(|p| vec![p]),
        ..Default::default()
    };
    let quit_item = MenuItemBuilder::with_id("menu-quit", format!("Quit {}", pkg.name))
        .accelerator("CmdOrCtrl+Q")
        .build(handle)?;
    let close_tab_item = MenuItemBuilder::with_id("menu-close-tab", "Close Tab")
        .accelerator("CmdOrCtrl+W")
        .build(handle)?;
    let app_menu = Submenu::with_items(
        handle,
        pkg.name.clone(),
        true,
        &[
            &PredefinedMenuItem::about(handle, None, Some(about))?,
            &PredefinedMenuItem::separator(handle)?,
            &PredefinedMenuItem::services(handle, None)?,
            &PredefinedMenuItem::separator(handle)?,
            &PredefinedMenuItem::hide(handle, None)?,
            &PredefinedMenuItem::hide_others(handle, None)?,
            &PredefinedMenuItem::show_all(handle, None)?,
            &PredefinedMenuItem::separator(handle)?,
            &quit_item,
        ],
    )?;
    let file_menu = Submenu::with_items(handle, "File", true, &[&close_tab_item])?;
    let edit_menu = Submenu::with_items(
        handle,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(handle, None)?,
            &PredefinedMenuItem::redo(handle, None)?,
            &PredefinedMenuItem::separator(handle)?,
            &PredefinedMenuItem::cut(handle, None)?,
            &PredefinedMenuItem::copy(handle, None)?,
            &PredefinedMenuItem::paste(handle, None)?,
            &PredefinedMenuItem::select_all(handle, None)?,
        ],
    )?;
    let view_menu = Submenu::with_items(
        handle,
        "View",
        true,
        &[&PredefinedMenuItem::fullscreen(handle, None)?],
    )?;
    let window_menu = Submenu::with_id_and_items(
        handle,
        WINDOW_SUBMENU_ID,
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(handle, None)?,
            &PredefinedMenuItem::maximize(handle, None)?,
        ],
    )?;
    let help_menu = Submenu::with_id_and_items(handle, HELP_SUBMENU_ID, "Help", true, &[])?;
    let menu = Menu::with_items(
        handle,
        &[&app_menu, &file_menu, &edit_menu, &view_menu, &window_menu, &help_menu],
    )?;
    app.set_menu(menu)?;
    app.on_menu_event(|app, ev| {
        use tauri::Emitter;
        match ev.id().as_ref() {
            "menu-close-tab" => {
                let _ = app.emit_to("main", "app-close-shortcut", ());
            }
            "menu-quit" => {
                mark_quitting();
                desktop_power::release_keep_awake();
                app.exit(0);
            }
            _ => {}
        }
    });
    Ok(())
}

/// Default window is 1320×800; if the screen can't fit it (e.g. a 1366×768 laptop), shrink to 92% of the work area and center
#[cfg(desktop)]
fn fit_to_screen(w: &tauri::WebviewWindow) {
    let (Ok(Some(m)), Ok(size)) = (w.current_monitor(), w.outer_size()) else { return };
    let area = m.work_area().size;
    let max_w = area.width * 92 / 100;
    let max_h = area.height * 92 / 100;
    if size.width > max_w || size.height > max_h {
        let _ = w.set_size(tauri::PhysicalSize::new(size.width.min(max_w), size.height.min(max_h)));
        let _ = w.center();
    }
}

/// Bring the main window to the front (a second launch hands over to the running instance)
#[cfg(desktop)]
fn show_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Activate the main desktop window and transfer keyboard focus into the main WebView.
///
/// External file drops from Explorer/Finder leave OS foreground focus on the drag source;
/// on Windows, WebView2's inner HWND also needs `MoveFocus` after foreground activation.
#[tauri::command]
async fn focus_main_window(app: tauri::AppHandle, webview: tauri::Webview) {
    if webview.label() != "main" {
        return;
    }
    #[cfg(windows)]
    {
        let Some(w) = app.get_webview_window("main") else {
            return;
        };
        if w.is_minimized().unwrap_or(false) {
            let _ = w.unminimize();
        }
        let _ = w.show();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let dispatched = w.with_webview(move |pw| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC;
                use windows::Win32::Foundation::HWND;
                use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
                use windows::Win32::UI::WindowsAndMessaging::{
                    BringWindowToTop, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId,
                    IsIconic, SetForegroundWindow, ShowWindow, GA_ROOT, SW_RESTORE,
                };
                let mut parent_hwnd = HWND::default();
                if pw.controller().ParentWindow(&mut parent_hwnd).is_ok() && !parent_hwnd.is_invalid() {
                    let root = GetAncestor(parent_hwnd, GA_ROOT);
                    let top_hwnd = if !root.is_invalid() { root } else { parent_hwnd };
                    if IsIconic(top_hwnd).as_bool() {
                        let _ = ShowWindow(top_hwnd, SW_RESTORE);
                    }
                    let fg = GetForegroundWindow();
                    if fg != top_hwnd {
                        let ok = SetForegroundWindow(top_hwnd).as_bool();
                        if !ok && !fg.is_invalid() {
                            let fg_tid = GetWindowThreadProcessId(fg, None);
                            let cur_tid = GetCurrentThreadId();
                            if fg_tid != 0 && fg_tid != cur_tid {
                                let attached = AttachThreadInput(cur_tid, fg_tid, true).as_bool();
                                let _ = BringWindowToTop(top_hwnd);
                                let _ = SetForegroundWindow(top_hwnd);
                                if attached {
                                    let _ = AttachThreadInput(cur_tid, fg_tid, false);
                                }
                            } else {
                                let _ = BringWindowToTop(top_hwnd);
                            }
                        }
                    }
                }
                let _ = pw
                    .controller()
                    .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }));
            let _ = tx.send(());
        });
        if dispatched.is_ok() {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), rx).await;
        } else {
            let _ = w.set_focus();
        }
    }
    #[cfg(all(desktop, not(windows)))]
    {
        if let Some(w) = app.get_webview_window("main") {
            if w.is_minimized().unwrap_or(false) {
                let _ = w.unminimize();
            }
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
    #[cfg(mobile)]
    {
        let _ = app;
    }
}

/// Strict app-origin allowlist used on Windows where WebView2 `NavigationStarting` fires only for top-level
/// `"main"` WebView navigations (and `web:` tabs live in separate child WebViews).
fn is_allowed_main_navigation_strict(url: &tauri::Url, allow_dev: bool) -> bool {
    if url.as_str() == "about:blank" {
        return true;
    }
    match (url.scheme(), url.host_str(), url.port()) {
        ("tauri", Some("localhost"), None) => true,
        ("http" | "https", Some("tauri.localhost"), None) => true,
        ("http", Some("localhost" | "127.0.0.1"), Some(1420)) if allow_dev => true,
        _ => false,
    }
}

/// Subframe-compatible allowlist for non-Windows platforms where `wry`'s `on_navigation` also fires for
/// `<iframe>` subframes inside `"main"` (sandboxed previews, PDF blob iframes, and non-Windows web tabs):
/// allows the app origin, `about:blank`, app-origin `blob:` URLs, `ahfs` preview frames, and `http(s)`
/// subframe URLs while still blocking `file:`, `javascript:`, `data:`, non-app `blob:`, `ipc:`, `asset:`,
/// internal `ipc.localhost` / `asset.localhost` / non-default `tauri.localhost` / `ahfs.localhost` hosts,
/// and unknown schemes.
#[cfg_attr(windows, allow(dead_code))]
fn is_allowed_main_navigation_with_subframes(url: &tauri::Url, allow_dev: bool) -> bool {
    if is_allowed_main_navigation_strict(url, allow_dev) {
        return true;
    }
    match (url.scheme(), url.host_str(), url.port()) {
        ("blob", None, None) => tauri::Url::parse(url.path())
            .ok()
            .is_some_and(|inner| {
                inner.as_str() != "about:blank"
                    && is_allowed_main_navigation_strict(&inner, allow_dev)
            }),
        ("ahfs", Some("localhost"), None) => true,
        ("http", Some("ahfs.localhost"), None) => true,
        ("http" | "https", Some(host), _) => {
            let h = host.trim_end_matches('.');
            !h.eq_ignore_ascii_case("ipc.localhost")
                && !h.eq_ignore_ascii_case("asset.localhost")
                && !h.eq_ignore_ascii_case("tauri.localhost")
                && !h.eq_ignore_ascii_case("ahfs.localhost")
        }
        _ => false,
    }
}

/// Restrict navigations on the `"main"` WebView without interfering with child `web:` WebViews.
fn is_allowed_main_navigation(url: &tauri::Url) -> bool {
    #[cfg(windows)]
    {
        is_allowed_main_navigation_strict(url, cfg!(debug_assertions))
    }
    #[cfg(not(windows))]
    {
        is_allowed_main_navigation_with_subframes(url, cfg!(debug_assertions))
    }
}

/// There's no local yi-agentd on mobile; it can only connect to SSH hosts or to computers via a relay
#[cfg_attr(target_os = "android", allow(dead_code))]
const LOCAL_SUPPORTED: bool = cfg!(not(any(target_os = "android", target_os = "ios")));

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    diagnostics::install_early_hooks();
    #[cfg(target_os = "ios")]
    let ios_hub: Arc<std::sync::Mutex<Option<Arc<ClientHub>>>> = Default::default();
    #[cfg(target_os = "ios")]
    let ios_hub_setup = ios_hub.clone();

    let builder = tauri::Builder::default();
    // Register first so duplicate launches exit before starting clients or Bots.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
        show_main(app);
    }));
    let builder = builder
        .plugin(
            tauri::plugin::Builder::<tauri::Wry, ()>::new("main-nav-guard")
                .on_navigation(|webview, url| webview.label() != "main" || is_allowed_main_navigation(url))
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init());
    #[cfg(mobile)]
    let builder = builder.plugin(tauri_plugin_opener::init());
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_dialog::init())
        // Remember window size and position and reopen with them next time
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updater::Pending::default());
    let builder = builder
        // Browser tabs, media streams, and sandboxed chat embeds: ahfs://localhost/<token>/<relative path> (http://ahfs.localhost/… on Windows / Android)
        .register_asynchronous_uri_scheme_protocol("ahfs", |ctx, req, responder| {
            if req.method() == tauri::http::Method::OPTIONS {
                let preflight = tauri::http::Response::builder()
                    .status(204)
                    .header("Access-Control-Allow-Origin", "*")
                    .header("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS")
                    .header("Access-Control-Allow-Headers", "Range")
                    .header("Access-Control-Expose-Headers", "Content-Range, Accept-Ranges, Content-Length")
                    .header("Access-Control-Max-Age", "600")
                    .body(Vec::new())
                    .unwrap();
                responder.respond(preflight);
                return;
            }
            let hub = ctx.app_handle().state::<Hub>().0.clone();
            let path = req.uri().path().to_string();
            let head_only = req.method() == tauri::http::Method::HEAD;
            let range = req
                .headers()
                .get("range")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            tauri::async_runtime::spawn(async move {
                let resp = match hub.serve_preview_range(&path, range.as_deref(), head_only).await {
                    Ok(pr) => {
                        let mut b = tauri::http::Response::builder()
                            .status(pr.status)
                            .header("Content-Type", pr.content_type)
                            .header("Content-Length", pr.content_length.to_string())
                            .header("Access-Control-Allow-Origin", "*")
                            .header("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS")
                            .header("Access-Control-Allow-Headers", "Range")
                            .header("Access-Control-Expose-Headers", "Content-Range, Accept-Ranges, Content-Length")
                            .header("Cache-Control", "no-cache")
                            .header("Referrer-Policy", "no-referrer")
                            .header("X-Content-Type-Options", "nosniff");
                        if pr.accept_ranges {
                            b = b.header("Accept-Ranges", "bytes");
                        }
                        if let Some(cr) = pr.content_range {
                            b = b.header("Content-Range", cr);
                        }
                        if let Some(csp) = pr.csp {
                            b = b.header("Content-Security-Policy", csp);
                        }
                        b.body(pr.body).unwrap()
                    }
                    Err(e) => {
                        let body = if head_only { Vec::new() } else { e.into_bytes() };
                        tauri::http::Response::builder()
                            .status(404)
                            .header("Content-Type", "text/plain; charset=utf-8")
                            .header("Content-Length", body.len().to_string())
                            .header("Access-Control-Allow-Origin", "*")
                            .header("Cache-Control", "no-cache")
                            .header("X-Content-Type-Options", "nosniff")
                            .body(body)
                            .unwrap()
                    }
                };
                responder.respond(resp);
            });
        })
        .setup(move |app| {
            let data_dir = app.path().app_data_dir()?;
            diagnostics::init(&data_dir, &app.package_info().version.to_string());
            #[cfg(target_os = "macos")]
            if let Err(e) = setup_macos_menu(app) {
                eprintln!("failed to configure macOS menu: {e:#}");
            }
            #[cfg(desktop)]
            if let Some(w) = app.get_webview_window("main") {
                fit_to_screen(&w);
                #[cfg(windows)]
                {
                    dropfiles::setup(app.handle(), &w);
                    diagnostics::setup_main_webview_guards(&w);
                }
            }
            let sink = hub_events::make_main_sink(app.handle().clone());
            #[cfg(target_os = "android")]
            {
                // On Android, the single ClientHub lives in the `:background` process behind `bg-hub.sock`.
                let sock = data_dir.join("bg-hub.sock");
                let proxy = tauri::async_runtime::block_on(async move {
                    yi_client::ipc_bridge::connect_unix_proxy(sock, sink)
                });
                app.manage(Hub(HubBackend::Proxy(proxy)));
            }
            #[cfg(not(target_os = "android"))]
            {
                // yi-agentd builds for every platform bundled in the installer, for automatic deployment to SSH hosts; not shipped on mobile
                let yi_agentd_dir = if LOCAL_SUPPORTED {
                    app.path().resource_dir().ok().map(|d| d.join("yi-agentd-dist"))
                } else {
                    None
                };
                // ClientHub::new spawns background tasks for auto-connecting hosts, so it must be called inside the tokio runtime
                let dir = data_dir.clone();
                let hub = tauri::async_runtime::block_on(async move {
                    #[cfg(target_os = "ios")]
                    {
                        ClientHub::new_mobile(dir, yi_agentd_dir, LOCAL_SUPPORTED, sink, false, true, false)
                    }
                    #[cfg(not(target_os = "ios"))]
                    {
                        ClientHub::new(dir, yi_agentd_dir, LOCAL_SUPPORTED, sink)
                    }
                });
                #[cfg(target_os = "ios")]
                {
                    *ios_hub_setup.lock().unwrap() = Some(hub.clone());
                }
                #[cfg(desktop)]
                {
                    desktop_power::setup_tray(app);
                    desktop_power::spawn_sleep_resume_watcher(hub.clone());
                    // Unified Notes run in the desktop app; phones and yi-web reach them through the desktop.
                    // Bots run directly inside yi-agentd.
                    let h_notes = hub.clone();
                    let notes_dir = data_dir.clone();
                    let notes = tauri::async_runtime::block_on(async move {
                        let dev = yi_client::api::device_name();
                        yi_notes::start(&h_notes, &notes_dir, &dev)
                    });
                    if let Err(e) = notes {
                        eprintln!("failed to start Notes: {e:#}");
                    }
                }
                #[cfg(mobile)]
                let _ = data_dir;
                app.manage(Hub(HubBackend::Local(hub)));
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            hub_call,
            save_file,
            pick_folder,
            pick_files,
            clipfiles::clipboard_files,
            clipfiles::clipboard_entries,
            clipfiles::write_clipboard_image,
            dropfiles::dropped_files,
            focus_main_window,
            hide_main_window,
            desktop_power::set_keep_awake,
            desktop_power::set_tray_badge,
            updater::update_check,
            updater::update_download,
            updater::update_install,
            webtab::webtab_open,
            webtab::webtab_bounds,
            webtab::webtab_nav,
            webtab::webtab_close,
            webtab::webtab_reset,
            webtab::webtab_capture,
            webtab::webtab_toggle_inspect,
            webtab::webtab_cookies_list,
            webtab::webtab_cookies_set,
            webtab::webtab_cookies_import,
            webtab::webtab_cookies_delete,
            webtab::webtab_clear_data,
            webtab::webtab_clear_profile_data,
            webtab::webtab_profile_cookies_state,
            webtab::webtab_profile_cookies_list,
            webtab::webtab_profile_cookies_import,
            webtab::webtab_open_devtools,
            webtab::webtab_set_zoom,
            webtab::webtab_downloads_dir,
            webtab::webtab_open_path,
            webtab::webtab_cancel_download,
            webtab::webtab_profile_size,
            webtab::webtab_profile_clone,
            webtab::webtab_profile_delete
        ]);

    #[cfg(target_os = "ios")]
    {
        let suspended_at: Arc<std::sync::Mutex<Option<std::time::Instant>>> = Default::default();
        let suspend_timer: Arc<std::sync::Mutex<Option<tauri::async_runtime::JoinHandle<()>>>> = Default::default();
        let app = builder.build(tauri::generate_context!()).expect("failed to start Yi Console");
        app.run(move |_handle, event| {
            let Some(hub) = ios_hub.lock().unwrap().clone() else { return };
            match event {
                tauri::RunEvent::WindowEvent {
                    event: tauri::WindowEvent::Suspended,
                    ..
                } => {
                    {
                        let mut sat = suspended_at.lock().unwrap();
                        if sat.is_none() {
                            *sat = Some(std::time::Instant::now());
                        }
                    }
                    let hub_bg = hub.clone();
                    tauri::async_runtime::spawn(async move {
                        hub_bg.set_lifecycle(false, None);
                    });
                    let hub_t = hub;
                    let handle = tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                        hub_t.on_background_suspend();
                    });
                    if let Some(prev) = suspend_timer.lock().unwrap().replace(handle) {
                        prev.abort();
                    }
                }
                tauri::RunEvent::WindowEvent {
                    event: tauri::WindowEvent::Resumed | tauri::WindowEvent::Focused(true),
                    ..
                }
                | tauri::RunEvent::Resumed => {
                    if let Some(prev) = suspend_timer.lock().unwrap().take() {
                        prev.abort();
                    }
                    if let Some(at) = suspended_at.lock().unwrap().take() {
                        let secs = at.elapsed().as_secs();
                        tauri::async_runtime::spawn(async move {
                            hub.on_foreground_resume(secs);
                        });
                    }
                }
                _ => {}
            }
        });
    }
    #[cfg(desktop)]
    let builder = builder.on_window_event(|w, event| match event {
        tauri::WindowEvent::CloseRequested { api, .. } => {
            diagnostics::log_event("window.closeRequested", &format!("label={}", w.label()));
            #[cfg(target_os = "macos")]
            if w.label() == "main" && !QUITTING.load(std::sync::atomic::Ordering::SeqCst) {
                api.prevent_close();
                let _ = w.hide();
            }
            #[cfg(not(target_os = "macos"))]
            let _ = api;
        }
        tauri::WindowEvent::Destroyed => {
            diagnostics::log_event("window.destroyed", &format!("label={}", w.label()));
        }
        #[cfg(windows)]
        tauri::WindowEvent::Resized(_) if w.label() == "main" => {
            if let Some(wv) = w.app_handle().get_webview_window("main") {
                if let Ok(min) = w.is_minimized() {
                    diagnostics::set_main_memory_usage_low(&wv, min);
                }
            }
        }
        #[cfg(windows)]
        tauri::WindowEvent::Focused(true) if w.label() == "main" => {
            if let Some(wv) = w.app_handle().get_webview_window("main") {
                diagnostics::set_main_memory_usage_low(&wv, false);
            }
        }
        _ => {}
    });

    #[cfg(not(target_os = "ios"))]
    {
        let app = builder.build(tauri::generate_context!()).expect("failed to start Yi Console");
        app.run(|handle, event| match event {
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { has_visible_windows, .. } => {
                if !has_visible_windows {
                    show_main(handle);
                }
            }
            tauri::RunEvent::ExitRequested { code, .. } => {
                let _ = handle;
                diagnostics::log_event("app.exitRequested", &format!("code={code:?}"));
            }
            tauri::RunEvent::Exit => {
                let _ = handle;
                #[cfg(desktop)]
                desktop_power::release_keep_awake();
                diagnostics::log_event("app.exit", "process exiting normally");
            }
            _ => {
                let _ = handle;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_allowed_main_navigation, is_allowed_main_navigation_strict,
        is_allowed_main_navigation_with_subframes,
    };

    #[test]
    fn main_nav_guard_strict_allows_only_app_origins_and_gates_dev_port() {
        for ok in [
            "about:blank",
            "tauri://localhost",
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "http://tauri.localhost/session/abc",
            "https://tauri.localhost/",
        ] {
            let u = tauri::Url::parse(ok).unwrap();
            assert!(is_allowed_main_navigation_strict(&u, false), "expected allowed in release: {ok}");
            assert!(is_allowed_main_navigation_strict(&u, true), "expected allowed in debug: {ok}");
        }

        // Dev server URLs are permitted only when debug_assertions (`allow_dev == true`)
        for dev in ["http://localhost:1420/", "http://127.0.0.1:1420/index.html"] {
            let u = tauri::Url::parse(dev).unwrap();
            assert!(is_allowed_main_navigation_strict(&u, true), "expected allowed in debug: {dev}");
            assert!(!is_allowed_main_navigation_strict(&u, false), "expected blocked in release: {dev}");
        }

        for blocked in [
            "file:///etc/passwd",
            "file:///C:/Windows/win.ini",
            "https://evil.example/",
            "http://evil.example/download",
            "http://tauri.localhost:8080/",
            "http://ahfs.localhost/tok/page.html",
            "ahfs://localhost/tok/page.html",
            "http://localhost:3001/",
            "https://localhost:1420/",
            "javascript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "blob:http://tauri.localhost/1234",
            "ipc://localhost/cmd",
            "http://ipc.localhost/cmd",
            "asset://localhost/a.png",
            "http://asset.localhost/a.png",
        ] {
            let u = tauri::Url::parse(blocked).unwrap();
            assert!(!is_allowed_main_navigation_strict(&u, true), "expected blocked: {blocked}");
            assert!(!is_allowed_main_navigation_strict(&u, false), "expected blocked: {blocked}");
        }
    }

    #[test]
    fn main_nav_guard_non_windows_allows_ahfs_and_http_subframes_while_blocking_unsafe_schemes() {
        for ok in [
            "about:blank",
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/",
            "blob:tauri://localhost/550e8400-e29b-41d4-a716-446655440000",
            "blob:http://tauri.localhost/1234",
            "blob:https://tauri.localhost/1234",
            "ahfs://localhost/tok/index.html",
            "http://ahfs.localhost/tok/index.html",
            "https://example.com/embed",
            "http://127.0.0.1:3000/preview",
        ] {
            let u = tauri::Url::parse(ok).unwrap();
            assert!(is_allowed_main_navigation_with_subframes(&u, false), "expected allowed: {ok}");
        }

        // Dev-origin blob URLs are allowed only when allow_dev == true
        for dev_blob in [
            "blob:http://localhost:1420/1234",
            "blob:http://127.0.0.1:1420/1234",
        ] {
            let u = tauri::Url::parse(dev_blob).unwrap();
            assert!(is_allowed_main_navigation_with_subframes(&u, true), "expected allowed in debug: {dev_blob}");
            assert!(!is_allowed_main_navigation_with_subframes(&u, false), "expected blocked in release: {dev_blob}");
        }

        for blocked in [
            "file:///etc/passwd",
            "file:///Users/a/secret.txt",
            "javascript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "blob:https://evil.example/1234",
            "blob:null/1234",
            "blob:file:///etc/passwd",
            "blob:about:blank",
            "ipc://localhost/cmd",
            "http://ipc.localhost/cmd",
            "https://ipc.localhost/cmd",
            "asset://localhost/file",
            "http://asset.localhost/file",
            "https://asset.localhost/file",
            "http://tauri.localhost:8080/",
            "https://ahfs.localhost/tok/a.html",
            "http://ahfs.localhost:8080/tok/a.html",
            "ahfs://other/tok/a.html",
            "ftp://example.com/file",
            "custom://open",
        ] {
            let u = tauri::Url::parse(blocked).unwrap();
            assert!(!is_allowed_main_navigation_with_subframes(&u, false), "expected blocked: {blocked}");
            assert!(!is_allowed_main_navigation_with_subframes(&u, true), "expected blocked: {blocked}");
        }

        // Verify platform dispatcher preserves core invariants
        assert!(is_allowed_main_navigation(&tauri::Url::parse("about:blank").unwrap()));
        assert!(!is_allowed_main_navigation(&tauri::Url::parse("file:///etc/passwd").unwrap()));
        assert!(!is_allowed_main_navigation(&tauri::Url::parse("javascript:alert(1)").unwrap()));
    }
}
