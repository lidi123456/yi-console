//! Reads the paths of "copied files" from the system clipboard (Ctrl+C / Cmd+C in Explorer / Finder / a file manager),
//! and writes raw RGBA images to the native desktop clipboard without WebKit user-activation restrictions.
//! The WebView paste event only gives file contents (or a Finder file icon on macOS WKWebView), not disk paths;
//! with the path, a local session can @-reference the original file or folder instead of uploading a copy.
//! Returns an empty list when nothing can be read, and the frontend falls back as usual.

use serde::Serialize;
use std::path::Path;

#[derive(Clone, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardEntry {
    pub path: String,
    pub is_dir: bool,
}

/// Files copied to the clipboard (existing regular files only)
#[tauri::command]
pub async fn clipboard_files() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(|| {
        read()
            .into_iter()
            .filter(|p| Path::new(p).is_file())
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Files and directories copied to the clipboard (existing paths with `isDir` metadata)
#[tauri::command]
pub async fn clipboard_entries() -> Vec<ClipboardEntry> {
    tauri::async_runtime::spawn_blocking(|| {
        read()
            .into_iter()
            .filter_map(|path| {
                if path.is_empty() {
                    return None;
                }
                let meta = std::fs::metadata(Path::new(&path)).ok()?;
                Some(ClipboardEntry {
                    is_dir: meta.is_dir(),
                    path,
                })
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Write raw RGBA image bytes (base64-encoded) to the native OS clipboard on desktop.
/// Bypasses WKWebView's transient user-activation expiry across async canvas conversions.
#[tauri::command]
pub async fn write_clipboard_image(
    app: tauri::AppHandle,
    rgba_b64: String,
    width: u32,
    height: u32,
) -> Result<(), crate::HubCallError> {
    #[cfg(desktop)]
    {
        use base64::Engine;
        use tauri_plugin_clipboard_manager::ClipboardExt;
        if width == 0 || height == 0 {
            return Err(crate::HubCallError::from("Invalid image dimensions".to_string()));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| crate::HubCallError::from("Image dimensions overflow".to_string()))?;
        let rgba = tauri::async_runtime::spawn_blocking(move || {
            base64::engine::general_purpose::STANDARD
                .decode(rgba_b64)
                .map_err(|e| crate::HubCallError::from(format!("Invalid image data: {e}")))
        })
        .await
        .map_err(|e| crate::HubCallError::from(format!("{e}")))??;
        if rgba.len() != expected {
            return Err(crate::HubCallError::from("RGBA buffer size mismatch".to_string()));
        }
        tauri::async_runtime::spawn_blocking(move || {
            let img = tauri::image::Image::new_owned(rgba, width, height);
            app.clipboard()
                .write_image(&img)
                .map_err(|e| crate::HubCallError::from(format!("Failed to write clipboard image: {e}")))
        })
        .await
        .map_err(|e| crate::HubCallError::from(format!("{e}")))??;
        Ok(())
    }
    #[cfg(mobile)]
    {
        let _ = (app, rgba_b64, width, height);
        Err(crate::HubCallError::from(
            "Clipboard image write is not supported on mobile".to_string(),
        ))
    }
}

/// Parse JSON array of file paths emitted by the macOS JXA pasteboard reader, preserving
/// leading/trailing spaces and embedded newlines in valid POSIX filenames.
#[cfg(any(target_os = "macos", test))]
fn parse_clipboard_paths_json(stdout: &[u8]) -> Vec<String> {
    serde_json::from_slice::<Vec<String>>(stdout)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect()
}

#[cfg(windows)]
fn read() -> Vec<String> {
    // CF_HDROP: the file list Explorer puts on the clipboard when copying files
    clipboard_win::get_clipboard::<Vec<String>, _>(clipboard_win::formats::FileList).unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn read() -> Vec<String> {
    // Read modern NSURL file URLs (public.file-url) first, resolving file-reference URLs via `filePathURL`,
    // then fall back to legacy `NSFilenamesPboardType`. Emit JSON so spaces/newlines in filenames survive intact.
    let script = "\
        ObjC.import('AppKit');\
        var pb = $.NSPasteboard.generalPasteboard;\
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
        .map(|o| parse_clipboard_paths_json(&o.stdout))
        .unwrap_or_default()
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android"), not(target_os = "ios")))]
fn read() -> Vec<String> {
    // File managers put text/uri-list (file:// links, one per line) when copying files
    let tries: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--no-newline", "--type", "text/uri-list"]),
        ("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-o"]),
    ];
    for (cmd, args) in tries {
        if cmd == "wl-paste" && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            continue;
        }
        let Ok(o) = std::process::Command::new(cmd).args(args).output() else { continue };
        if !o.status.success() {
            continue;
        }
        let list: Vec<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.trim().strip_prefix("file://"))
            .map(|p| unpct(p.strip_prefix("localhost").unwrap_or(p)))
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    vec![]
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn read() -> Vec<String> {
    vec![]
}

/// Decode %XX escapes in a file:// link
#[allow(dead_code)]
fn unpct(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    /// Manual check: copy a few files in the system first, then cargo test -- --ignored --nocapture clipboard_now
    #[test]
    #[ignore]
    fn clipboard_now() {
        println!("CLIPBOARD_FILES={:?}", tauri::async_runtime::block_on(super::clipboard_files()));
    }

    #[test]
    fn unpct() {
        assert_eq!(super::unpct("/home/me/a%20b.txt"), "/home/me/a b.txt");
        assert_eq!(super::unpct("/tmp/%E4%B8%AD.md"), "/tmp/中.md");
        assert_eq!(super::unpct("/tmp/100%"), "/tmp/100%");
        assert_eq!(super::unpct("/tmp/x%2"), "/tmp/x%2");
    }

    #[test]
    fn parse_clipboard_paths_json_preserves_spaces_and_newlines() {
        let raw = serde_json::to_vec(&vec![
            "/Users/me/ leading space .txt",
            "/Users/me/line1\nline2.md",
            "",
            "/Users/me/docs",
        ])
        .unwrap();
        assert_eq!(
            super::parse_clipboard_paths_json(&raw),
            vec![
                "/Users/me/ leading space .txt".to_string(),
                "/Users/me/line1\nline2.md".to_string(),
                "/Users/me/docs".to_string(),
            ]
        );
        assert!(super::parse_clipboard_paths_json(b"not-json").is_empty());
    }
}
