//! Resolves real local file system paths for files dropped onto the desktop app.
//!
//! - On Windows (WebView2), the window keeps `dragDropEnabled: false` so HTML5 `draggable` items
//!   (file tree rows, queue items, accounts) continue working. On drop (or `<input type="file">`),
//!   the frontend sends the `File` objects via
//!   `chrome.webview.postMessageWithAdditionalObjects(JSON.stringify({ __yiDropPaths: id }), files)`
//!   and receives their disk paths over the `"drop-paths"` Tauri event.
//!   Note: the message MUST be a JS string (not a plain object) because wry's earlier
//!   `WebMessageReceived` handler calls `TryGetWebMessageAsString()?`, returning `E_INVALIDARG` on
//!   non-string messages and causing WebView2 to abort subsequent handlers.
//! - On macOS, `dropped_files` reads the system drag pasteboard (`NSPasteboardNameDrag`) so dropped
//!   Finder files and folders resolve to their original paths without enabling native drag interception.

use serde::Serialize;

#[derive(Clone, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DroppedEntry {
    pub path: String,
    pub is_dir: bool,
}

/// Files or folders from the OS drag pasteboard on desktop platforms without WebView2 `AdditionalObjects`
/// (currently macOS). Returns an empty list elsewhere, and the frontend uses WebView2 or uploads as usual.
#[tauri::command]
pub async fn dropped_files() -> Vec<DroppedEntry> {
    tauri::async_runtime::spawn_blocking(read_os_drag_entries)
        .await
        .unwrap_or_default()
}

#[cfg(any(windows, target_os = "macos", test))]
fn entry_from_path(path: String) -> Option<DroppedEntry> {
    if path.is_empty() {
        return None;
    }
    let meta = std::fs::metadata(std::path::Path::new(&path)).ok()?;
    Some(DroppedEntry {
        is_dir: meta.is_dir(),
        path,
    })
}

/// Parse JSON array of file paths emitted by the macOS JXA drag-pasteboard reader, preserving
/// leading/trailing spaces and embedded newlines in valid POSIX filenames.
#[cfg(any(target_os = "macos", test))]
fn parse_drag_paths_json(stdout: &[u8]) -> Vec<String> {
    serde_json::from_slice::<Vec<String>>(stdout)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect()
}

#[cfg(target_os = "macos")]
fn read_os_drag_entries() -> Vec<DroppedEntry> {
    // Finder writes dragged files/folders to the system drag pasteboard (NSPasteboardNameDrag / NSDragPboard).
    // Check `!obj.isNil()` explicitly because JXA wraps ObjC `nil` in a truthy proxy object.
    // Emit JSON so filenames with leading/trailing spaces or newlines survive intact.
    let script = "\
        ObjC.import('AppKit');\
        var name = $.NSPasteboardNameDrag || $.NSDragPboard || $('Apple CFPasteboard drag');\
        var pb = $.NSPasteboard.pasteboardWithName(name);\
        var out = [];\
        if (pb && !pb.isNil()) {\
          var urls = pb.readObjectsForClassesOptions($([$.NSURL]), $({ NSPasteboardURLReadingFileURLsOnlyKey: true }));\
          if (urls && !urls.isNil() && urls.count > 0) {\
            for (var i = 0; i < urls.count; i++) {\
              var u = urls.objectAtIndex(i);\
              if (!u || u.isNil()) continue;\
              var fu = u.filePathURL;\
              var p = (fu && !fu.isNil() && ObjC.unwrap(fu.path)) || ObjC.unwrap(u.path);\
              if (typeof p === 'string' && p.length > 0) out.push(p);\
            }\
          }\
          if (out.length === 0) {\
            var legacy = ObjC.deepUnwrap(pb.propertyListForType('NSFilenamesPboardType'));\
            if (Array.isArray(legacy)) {\
              for (var j = 0; j < legacy.length; j++) {\
                if (typeof legacy[j] === 'string' && legacy[j].length > 0) out.push(legacy[j]);\
              }\
            }\
          }\
        }\
        JSON.stringify(out)";
    std::process::Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", script])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            parse_drag_paths_json(&o.stdout)
                .into_iter()
                .filter_map(entry_from_path)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(target_os = "macos"))]
fn read_os_drag_entries() -> Vec<DroppedEntry> {
    vec![]
}

#[cfg(any(windows, test))]
#[derive(serde::Deserialize)]
struct DropReq {
    #[serde(rename = "__yiDropPaths")]
    id: String,
}

/// Parse `{ "__yiDropPaths": "<id>" }` from WebView2's JSON message representation, accepting both
/// a JSON-encoded string (`"{\"__yiDropPaths\":\"...\"}"`, sent so wry's string handler succeeds)
/// and a raw JSON object (`{"__yiDropPaths":"..."}`). Non-matching messages return `None`.
#[cfg(any(windows, test))]
fn parse_drop_req(raw_json: &str) -> Option<String> {
    let inner = serde_json::from_str::<String>(raw_json).ok();
    let payload = inner.as_deref().unwrap_or(raw_json);
    let req: DropReq = serde_json::from_str(payload).ok()?;
    (!req.id.is_empty()).then_some(req.id)
}

/// Verify that a WebMessage came from the same non-opaque origin as the top-level main WebView document.
/// Rejects opaque origins (`"null"`, such as `about:blank`, `data:`, or `file:`) and malformed URLs.
#[cfg(any(windows, test))]
fn origins_match(expected_url: &str, source_url: &str) -> bool {
    let Some(expected) = tauri::Url::parse(expected_url)
        .ok()
        .map(|u| u.origin().ascii_serialization())
    else {
        return false;
    };
    if expected == "null" {
        return false;
    }
    let Some(source) = tauri::Url::parse(source_url)
        .ok()
        .map(|u| u.origin().ascii_serialization())
    else {
        return false;
    };
    source == expected
}

/// Strip the Windows verbatim prefix (`\\?\C:\...`) when followed by an ASCII drive letter.
#[cfg(any(windows, test))]
fn strip_verbatim(p: &str) -> String {
    let bytes = p.as_bytes();
    if bytes.len() >= 6
        && bytes.starts_with(br"\\?\")
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
    {
        p[4..].to_string()
    } else {
        p.to_string()
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use tauri::{AppHandle, Emitter, WebviewWindow};
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2File, ICoreWebView2WebMessageReceivedEventArgs2,
    };
    use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
    use windows::core::{Interface, PWSTR};

    #[derive(Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct DropPathsEvent {
        id: String,
        entries: Vec<Option<DroppedEntry>>,
    }

    pub fn setup(app: &AppHandle, w: &WebviewWindow) {
        let app = app.clone();
        let _ = w.with_webview(move |pw| {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                let Ok(core) = pw.controller().CoreWebView2() else {
                    return;
                };
                let mut token: i64 = 0;
                let handler = WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let Some(args) = args else {
                            return;
                        };
                        let json = {
                            let mut raw = PWSTR::null();
                            if args.WebMessageAsJson(&mut raw).is_err() {
                                return;
                            }
                            take_pwstr(raw)
                        };
                        let Some(id) = parse_drop_req(&json) else {
                            return;
                        };
                        let src = {
                            let mut raw = PWSTR::null();
                            if args.Source(&mut raw).is_err() {
                                return;
                            }
                            take_pwstr(raw)
                        };
                        // Read the top-level document URL directly from `sender` on the UI thread;
                        // never fall back to `tauri::Webview::url()`, which could re-enter the dispatcher.
                        let Some(expected_url) = sender.as_ref().and_then(|wv| {
                            let mut raw = PWSTR::null();
                            wv.Source(&mut raw).ok()?;
                            Some(take_pwstr(raw))
                        }) else {
                            return;
                        };
                        if !origins_match(&expected_url, &src) {
                            return;
                        }

                        let mut entries = Vec::new();
                        if let Ok(args2) = args.cast::<ICoreWebView2WebMessageReceivedEventArgs2>() {
                            if let Ok(col) = args2.AdditionalObjects() {
                                let mut count = 0u32;
                                if col.Count(&mut count).is_ok() {
                                    entries.reserve(count as usize);
                                    for i in 0..count {
                                        let entry = (|| -> Option<DroppedEntry> {
                                            let item = col.GetValueAtIndex(i).ok()?;
                                            let file = item.cast::<ICoreWebView2File>().ok()?;
                                            let mut raw = PWSTR::null();
                                            file.Path(&mut raw).ok()?;
                                            let path = strip_verbatim(&take_pwstr(raw));
                                            entry_from_path(path)
                                        })();
                                        entries.push(entry);
                                    }
                                }
                            }
                        }

                        let _ = app.emit_to("main", "drop-paths", DropPathsEvent { id, entries });
                    }))
                    .is_err()
                    {
                        crate::diagnostics::log_event("dropfiles.panic", "WebMessageReceived callback panicked");
                    }
                    Ok(())
                }));
                let _ = core.add_WebMessageReceived(&handler, &mut token);
            }))
            .is_err()
            {
                crate::diagnostics::log_event("dropfiles.panic", "setup with_webview closure panicked");
            }
        });
    }
}

#[cfg(windows)]
pub use win::setup;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_drop_request_only() {
        assert_eq!(parse_drop_req(r#"{"__yiDropPaths":"req-1"}"#), Some("req-1".into()));
        assert_eq!(parse_drop_req(r#""{\"__yiDropPaths\":\"req-2\"}""#), Some("req-2".into()));
        assert_eq!(parse_drop_req(r#"{"__yiDropPaths":""}"#), None);
        assert_eq!(parse_drop_req(r#""{\"__yiDropPaths\":\"\"}""#), None);
        assert_eq!(parse_drop_req(r#""plain-ipc-string""#), None);
        assert_eq!(parse_drop_req(r#"{"cmd":"hub_call"}"#), None);
        assert_eq!(parse_drop_req(r#""{\"cmd\":\"hub_call\"}""#), None);
        assert_eq!(parse_drop_req("not-json"), None);
    }

    #[test]
    fn matches_non_opaque_origins_only() {
        assert!(origins_match("http://tauri.localhost/", "http://tauri.localhost/session/1"));
        assert!(origins_match("http://localhost:1420/", "http://localhost:1420/index.html"));
        assert!(!origins_match("http://tauri.localhost/", "https://evil.example/"));
        assert!(!origins_match("http://tauri.localhost/", "http://ahfs.localhost/tok/a.html"));
        assert!(!origins_match("about:blank", "about:blank"));
        assert!(!origins_match("data:text/html,hi", "data:text/html,hi"));
        assert!(!origins_match("file:///C:/a.html", "file:///C:/b.html"));
        assert!(!origins_match("", "http://tauri.localhost/"));
        assert!(!origins_match("not-a-url", "not-a-url"));
    }

    #[test]
    fn parses_drag_paths_json_preserving_spaces_and_newlines() {
        let raw = br#"["/tmp/ leading and trailing ", "/tmp/line1\nline2.txt", ""]"#;
        assert_eq!(
            parse_drag_paths_json(raw),
            vec!["/tmp/ leading and trailing ".to_string(), "/tmp/line1\nline2.txt".to_string()]
        );
        assert!(parse_drag_paths_json(b"not-json").is_empty());
    }

    #[test]
    fn strips_verbatim_drive_prefix() {
        assert_eq!(strip_verbatim(r"\\?\D:\work\a.txt"), r"D:\work\a.txt");
        assert_eq!(strip_verbatim(r"\\?\c:\a.txt"), r"c:\a.txt");
        assert_eq!(strip_verbatim(r"\\?\UNC\server\share\a.txt"), r"\\?\UNC\server\share\a.txt");
        assert_eq!(strip_verbatim(r"D:\work\a.txt"), r"D:\work\a.txt");
    }
}
