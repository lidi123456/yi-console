//! File browsing: list directories, read files, plus writing, creating, renaming and deleting from the session's file panel.

use anyhow::Result;
use yi_proto::{error_codes, AppError, DirEntry, ErrorDetail};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAX_READ: u64 = 1024 * 1024;
/// Size limit for image previews in the file panel
const MAX_IMAGE: u64 = 10 * 1024 * 1024;
/// Dedicated `.ipynb` notebook limits (keeps generic `MAX_READ` at 1 MiB unchanged)
const MAX_NOTEBOOK_READ: u64 = 20 * 1024 * 1024;
const DEFAULT_INLINE_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_SINGLE_OUTPUT_BYTES: usize = 10 * 1024 * 1024;

fn map_not_found(path: &Path, e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        AppError::coded(
            error_codes::NOT_FOUND,
            "fs.notFound",
            format!("Path not found: {}", path.display()),
        )
        .param("path", path.display().to_string())
        .into()
    } else {
        e.into()
    }
}

fn dir_not_found(dir: &Path) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "fs.dirNotFound",
        format!("Directory not found: {}", dir.display()),
    )
    .param("path", dir.display().to_string())
    .into()
}

fn is_directory_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.isDirectory",
        "Path is a directory",
    )
    .into()
}

pub fn list(path: &str, show_hidden: bool) -> Result<Value> {
    let dir = crate::paths::expand(path);
    // Strip the \\?\ prefix canonicalize adds before listing, otherwise every child path carries it and the frontend can't match it against the root and git paths
    let dir = dir.canonicalize().map(|p| std::path::PathBuf::from(strip_verbatim(&p.display().to_string()))).unwrap_or(dir);
    let mut entries = vec![];
    for e in std::fs::read_dir(&dir).map_err(|e| map_not_found(&dir, e))?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let meta = match e.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        // Follow symlinks only when the entry itself is a symlink to avoid a redundant second stat per regular file
        let target_meta = if meta.file_type().is_symlink() {
            std::fs::metadata(e.path()).ok()
        } else {
            None
        };
        let eff = target_meta.as_ref().unwrap_or(&meta);
        entries.push(DirEntry {
            path: e.path().display().to_string(),
            name,
            is_dir: eff.is_dir(),
            size: eff.len(),
            modified: eff
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        });
    }
    entries.sort_by_cached_key(|a| (!a.is_dir, a.name.to_lowercase()));
    let path_str = strip_verbatim(&dir.display().to_string());
    Ok(json!({
        "path": path_str,
        "parent": dir.parent().map(|p| strip_verbatim(&p.display().to_string())),
        "entries": entries,
    }))
}

/// Read a file; with tail true, read only the last part of files that are too large (for viewing logs)
pub fn read(path: &str, tail: bool) -> Result<Value> {
    read_if_changed(path, tail, None)
}

/// Conditional variant of `read`: returns `{"unchanged": true, ...}` when `(modified, size)` still matches disk.
pub fn read_if_changed(path: &str, tail: bool, if_unchanged: Option<(i64, u64)>) -> Result<Value> {
    let p = crate::paths::expand(path);
    let meta = std::fs::metadata(&p).map_err(|e| map_not_found(&p, e))?;
    if meta.is_dir() {
        return Err(is_directory_err());
    }
    let mod_ms = mtime(&meta);
    if if_unchanged == Some((mod_ms, meta.len())) {
        return Ok(json!({
            "unchanged": true,
            "path": p.display().to_string(),
            "size": meta.len(),
            "modified": mod_ms,
        }));
    }
    let mut buf = vec![];
    let mut f = std::fs::File::open(&p)?;
    if tail && meta.len() > MAX_READ {
        f.seek(SeekFrom::End(-(MAX_READ as i64)))?;
    }
    f.take(MAX_READ + 1).read_to_end(&mut buf)?;
    let hit_limit = buf.len() as u64 > MAX_READ;
    if hit_limit {
        buf.truncate(MAX_READ as usize);
    }
    let truncated = hit_limit || meta.len() > MAX_READ;
    let binary = buf.iter().take(8000).any(|&b| b == 0);
    // Not valid UTF-8 (GBK and the like): shown lossily, so saving would write U+FFFD over the original bytes.
    // An incomplete trailing sequence is only expected when a non-tail read actually cut off at MAX_READ
    let not_utf8 = !binary && std::str::from_utf8(&buf).is_err_and(|e| !(hit_limit && !tail) || e.error_len().is_some());
    Ok(json!({
        "path": p.display().to_string(),
        "size": meta.len(),
        "modified": mod_ms,
        "truncated": truncated,
        "binary": binary,
        "notUtf8": not_utf8,
        "content": if binary { String::new() } else { String::from_utf8_lossy(&buf).to_string() },
    }))
}

/// Read an image: the whole file as base64, refusing anything over 10MB.
/// `strict` (images referenced in chat replies) checks the file header to confirm it really is an image and refuses otherwise:
/// the path comes from model output, and a reply containing `![](~/.ssh/id_rsa)` mustn't be able to read the private key.
/// `probe` only returns size and type without reading the content, for asking the user before downloading from a remote host
pub fn read_image(path: &str, strict: bool, probe: bool) -> Result<Value> {
    read_image_if_changed(path, strict, probe, None)
}

/// Conditional variant of `read_image`: skips reading/encoding when `(modified, size)` still matches disk.
pub fn read_image_if_changed(path: &str, strict: bool, probe: bool, if_unchanged: Option<(i64, u64)>) -> Result<Value> {
    use base64::Engine;
    let p = crate::paths::expand(path);
    let meta = std::fs::metadata(&p).map_err(|e| map_not_found(&p, e))?;
    if meta.is_dir() {
        return Err(is_directory_err());
    }
    let mime = if strict || probe {
        let mut head = vec![];
        std::fs::File::open(&p)?.take(512).read_to_end(&mut head)?;
        match sniff_image(&head) {
            Some(m) => m,
            None if strict => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "fs.notImage",
                    "File is not an image",
                )
                .into());
            }
            None => "",
        }
    } else {
        ""
    };
    let too_big = meta.len() > MAX_IMAGE;
    if probe {
        return Ok(json!({
            "path": p.display().to_string(),
            "size": meta.len(),
            "mimeType": mime,
            "tooBig": too_big,
        }));
    }
    if too_big {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.imageTooLarge",
            "Image exceeds 10MB preview limit",
        )
        .into());
    }
    let mod_ms = mtime(&meta);
    if if_unchanged == Some((mod_ms, meta.len())) {
        return Ok(json!({
            "unchanged": true,
            "path": p.display().to_string(),
            "size": meta.len(),
            "modified": mod_ms,
        }));
    }
    let buf = std::fs::read(&p)?;
    Ok(json!({
        "path": p.display().to_string(),
        "size": meta.len(),
        "modified": mod_ms,
        "mimeType": mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(buf),
    }))
}

/// Recognize image formats by file header: PNG / JPEG / GIF / WebP / BMP / ICO / SVG
fn sniff_image(h: &[u8]) -> Option<&'static str> {
    if h.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if h.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if h.len() >= 12 && &h[..4] == b"RIFF" && &h[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if h.starts_with(b"BM") && h.len() >= 14 {
        return Some("image/bmp");
    }
    if h.starts_with(&[0, 0, 1, 0]) && h.len() >= 6 {
        return Some("image/x-icon");
    }
    // SVG is text: after stripping BOM and whitespace it starts with <svg, or with <?xml / a comment / DOCTYPE followed by <svg
    let t = String::from_utf8_lossy(h);
    let t = t.trim_start_matches('\u{feff}').trim_start();
    if t.starts_with("<svg") || ((t.starts_with("<?xml") || t.starts_with("<!--") || t.starts_with("<!DOCTYPE svg")) && t.contains("<svg")) {
        return Some("image/svg+xml");
    }
    None
}

/// Limit for things that need the raw file content, like downloads and PDF previews: 50MB (about 67MB in JSON after base64)
pub(crate) const MAX_RAW: u64 = 50 * 1024 * 1024;
/// Defensive file size cap for streamed Range media previews (4 GiB)
pub(crate) const MAX_MEDIA: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum single Range read chunk returned over JSON-RPC (4 MiB raw -> ~5.3 MiB base64)
pub(crate) const MAX_RANGE_CHUNK: u64 = 4 * 1024 * 1024;

/// Probe or read a byte range of a video, audio, or HTML file with optional strict magic-byte validation.
/// Returns `rangeSupported: true` so clients can distinguish upgraded daemons from legacy text-fallback responses.
pub fn read_media(
    path: &str,
    media: &str,
    strict: bool,
    probe: bool,
    offset: Option<u64>,
    length: Option<u64>,
) -> Result<Value> {
    use base64::Engine;
    let p = crate::paths::expand(path);
    let mut f = std::fs::File::open(&p).map_err(|e| map_not_found(&p, e))?;
    let meta = f.metadata()?;
    if meta.is_dir() {
        return Err(is_directory_err());
    }
    let size = meta.len();
    let mod_ms = mtime(&meta);

    let mut head = Vec::new();
    (&mut f)
        .take(yi_proto::media::SNIFF_PREFIX_BYTES as u64)
        .read_to_end(&mut head)?;

    let (mime, max_limit) = match media {
        "video" => {
            let m = yi_proto::media::sniff_video(&head);
            if strict && m.is_none() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "fs.notVideo",
                    "File is not a supported video",
                )
                .into());
            }
            (m.unwrap_or(""), MAX_MEDIA)
        }
        "audio" => {
            let m = yi_proto::media::sniff_audio(&head);
            if strict && m.is_none() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "fs.notAudio",
                    "File is not a supported audio file",
                )
                .into());
            }
            (m.unwrap_or(""), MAX_MEDIA)
        }
        "html" => {
            if strict && !yi_proto::media::sniff_html(&head) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "fs.notHtml",
                    "File is not an HTML file",
                )
                .into());
            }
            ("text/html; charset=utf-8", MAX_RAW)
        }
        _ => {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidMediaKind",
                "Invalid media kind",
            )
            .into());
        }
    };

    let too_big = size > max_limit;
    if probe {
        return Ok(json!({
            "path": p.display().to_string(),
            "size": size,
            "modified": mod_ms,
            "mimeType": mime,
            "tooBig": too_big,
            "rangeSupported": true,
        }));
    }
    if too_big {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.fileTooLarge",
            "File exceeds preview size limit",
        )
        .into());
    }

    if offset.is_some() || length.is_some() {
        let off = offset.unwrap_or(0);
        if off > size {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidRange",
                "Byte range offset exceeds file size",
            )
            .into());
        }
        let avail = size - off;
        let want = length.unwrap_or(1024 * 1024).min(MAX_RANGE_CHUNK).min(avail);
        f.seek(SeekFrom::Start(off))?;
        let mut buf = Vec::with_capacity(want as usize);
        f.take(want).read_to_end(&mut buf)?;
        return Ok(json!({
            "path": p.display().to_string(),
            "size": size,
            "modified": mod_ms,
            "mimeType": mime,
            "offset": off,
            "length": buf.len(),
            "rangeSupported": true,
            "base64": base64::engine::general_purpose::STANDARD.encode(buf),
        }));
    }

    if size > MAX_RAW {
        let size_mb = format!("{:.1}", size as f64 / 1048576.0);
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.fileTooLargeWithSize",
            format!("File exceeds 50MB ({size_mb}MB)"),
        )
        .param("sizeMb", size_mb)
        .into());
    }
    f.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::with_capacity(size as usize);
    f.take(MAX_RAW + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_RAW {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.tooLarge",
            "File exceeds the 50MB size limit",
        )
        .into());
    }
    Ok(json!({
        "path": p.display().to_string(),
        "size": size,
        "modified": mod_ms,
        "mimeType": mime,
        "rangeSupported": true,
        "base64": base64::engine::general_purpose::STANDARD.encode(buf),
    }))
}

/// Read a byte range of a raw file (used by preview root serving for embedded media inside workspace HTML).
pub fn read_raw_range(path: &str, root: Option<&str>, offset: u64, length: u64) -> Result<Value> {
    use base64::Engine;
    let mut p = crate::paths::expand(path);
    if let Some(root) = root {
        let root_path = crate::paths::expand(root);
        let root = std::fs::canonicalize(&root_path).map_err(|e| map_not_found(&root_path, e))?;
        let real = std::fs::canonicalize(&p).map_err(|e| map_not_found(&p, e))?;
        if !real.starts_with(&root) {
            return Err(AppError::forbidden(
                "fs.outsidePreviewRoot",
                "Cannot read files outside the preview root",
            )
            .into());
        }
        p = real;
    }
    let mut f = std::fs::File::open(&p).map_err(|e| map_not_found(&p, e))?;
    let meta = f.metadata()?;
    if meta.is_dir() {
        return Err(is_directory_err());
    }
    let size = meta.len();
    if size > MAX_MEDIA {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.fileTooLarge",
            "File exceeds preview size limit",
        )
        .into());
    }
    if offset > size {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidRange",
            "Byte range offset exceeds file size",
        )
        .into());
    }
    let want = length.min(MAX_RANGE_CHUNK).min(size - offset);
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(want as usize);
    f.take(want).read_to_end(&mut buf)?;
    Ok(json!({
        "path": p.display().to_string(),
        "size": size,
        "modified": mtime(&meta),
        "offset": offset,
        "length": buf.len(),
        "rangeSupported": true,
        "base64": base64::engine::general_purpose::STANDARD.encode(buf),
    }))
}

/// Read a whole file as is and return base64 (downloads, PDF previews).
/// With root (web previews), only files inside root may be read: compare after resolving symlinks,
/// so a link to ~/.ssh placed in a repo can't be read by the preview page's scripts
pub fn read_raw(path: &str, root: Option<&str>) -> Result<Value> {
    read_raw_if_changed(path, root, None)
}

/// Conditional variant of `read_raw`: skips reading/encoding when `(modified, size)` still matches disk.
pub fn read_raw_if_changed(path: &str, root: Option<&str>, if_unchanged: Option<(i64, u64)>) -> Result<Value> {
    use base64::Engine;
    let mut p = crate::paths::expand(path);
    if let Some(root) = root {
        let root_path = crate::paths::expand(root);
        let root = std::fs::canonicalize(&root_path).map_err(|e| map_not_found(&root_path, e))?;
        let real = std::fs::canonicalize(&p).map_err(|e| map_not_found(&p, e))?;
        if !real.starts_with(&root) {
            return Err(AppError::forbidden(
                "fs.outsidePreviewRoot",
                "Cannot read files outside the preview root",
            )
            .into());
        }
        // Read the resolved path, so swapping the link after the check doesn't help
        p = real;
    }
    let meta = std::fs::metadata(&p).map_err(|e| map_not_found(&p, e))?;
    if meta.is_dir() {
        return Err(is_directory_err());
    }
    if meta.len() > MAX_RAW {
        let size_mb = format!("{:.1}", meta.len() as f64 / 1048576.0);
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.fileTooLargeWithSize",
            format!("File exceeds 50MB ({size_mb}MB)"),
        )
        .param("sizeMb", size_mb)
        .into());
    }
    let mod_ms = mtime(&meta);
    if if_unchanged == Some((mod_ms, meta.len())) {
        return Ok(json!({
            "unchanged": true,
            "path": p.display().to_string(),
            "size": meta.len(),
            "modified": mod_ms,
        }));
    }
    let buf = std::fs::read(&p)?;
    Ok(json!({
        "path": p.display().to_string(),
        "size": meta.len(),
        "modified": mod_ms,
        "base64": base64::engine::general_purpose::STANDARD.encode(buf),
    }))
}

/// Upload: write base64 content to a file (files dropped onto the file tree). Refuses if it exists and overwrite is false
pub fn upload(path: &str, data: &str, overwrite: bool) -> Result<Value> {
    use base64::Engine;
    let p = crate::paths::expand(path);
    if let Ok(m) = std::fs::metadata(&p) {
        if m.is_dir() {
            return Err(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "fs.dirAlreadyExists",
                "A folder with the same name already exists",
            )
            .into());
        }
        if !overwrite {
            return Err(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "fs.alreadyExists",
                "A file with the same name already exists",
            )
            .into());
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .map_err(|_| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidFileData",
                "Invalid file data",
            )
        })?;
    if bytes.len() as u64 > MAX_RAW {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.tooLarge",
            "File exceeds the 50MB size limit",
        )
        .into());
    }
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&p, bytes)?;
    let m = std::fs::metadata(&p)?;
    Ok(json!({ "path": p.display().to_string(), "size": m.len(), "modified": mtime(&m) }))
}

/// Strip Windows `\\?\` verbatim prefixes and normalize `/` to `\` for Win32 Shell APIs (`ILCreateFromPathW`, `ShellExecuteW`).
#[cfg(any(windows, test))]
fn normalize_windows_shell_path(s: &str) -> String {
    strip_verbatim(s).replace('/', "\\")
}

/// Return the parent directory of a normalized Windows path for `ShellExecuteW` reveal fallback,
/// or `None` for filesystem roots (`C:\`, `\\server\share`) that have no physical parent folder.
#[cfg(any(windows, test))]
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

#[cfg(windows)]
fn open_native_windows(path: &Path, reveal: bool) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows_sys::Win32::UI::Shell::{
        ILClone, ILCreateFromPathW, ILFindLastID, ILFree, ILRemoveLastID, SHOpenFolderAndSelectItems, ShellExecuteW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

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
                unsafe { ILFree(self.0 as *const _) };
            }
        }
    }

    fn com_init_err(reveal: bool, cause: String) -> anyhow::Error {
        AppError::i18n(
            if reveal { "fs.revealFailed" } else { "fs.openFailed" },
            if reveal {
                format!("Failed to reveal in file manager: {cause}")
            } else {
                format!("Failed to open path: {cause}")
            },
        )
        .param("cause", cause)
        .into()
    }

    fn run_in_sta<F>(reveal: bool, f: F) -> Result<()>
    where
        F: FnOnce() -> Result<()> + Send + 'static,
    {
        unsafe {
            let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            if hr == RPC_E_CHANGED_MODE {
                // Reused worker thread is already MTA; Shell APIs require STA, so run on a short-lived STA thread.
                return std::thread::spawn(move || {
                    let hr_sta = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
                    if hr_sta != S_OK && hr_sta != S_FALSE {
                        return Err(com_init_err(reveal, format!("COM initialization failed: 0x{:08x}", hr_sta as u32)));
                    }
                    let _com = ComGuard;
                    f()
                })
                .join()
                .map_err(|_| com_init_err(reveal, "STA worker thread panicked".to_string()))?;
            }
            if hr != S_OK && hr != S_FALSE {
                return Err(com_init_err(reveal, format!("COM initialization failed: 0x{:08x}", hr as u32)));
            }
            let _com = ComGuard;
            f()
        }
    }

    unsafe fn try_open_parent_dir(clean: &str, open_w: &[u16]) -> bool {
        let Some(parent_dir) = windows_reveal_fallback_parent(clean) else {
            return false;
        };
        if !Path::new(&parent_dir).is_dir() {
            return false;
        }
        let parent_w: Vec<u16> = std::ffi::OsStr::new(&parent_dir).encode_wide().chain(Some(0)).collect();
        let rc = ShellExecuteW(
            std::ptr::null_mut(),
            open_w.as_ptr(),
            parent_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        ) as isize;
        rc > 32
    }

    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let clean = normalize_windows_shell_path(&resolved.to_string_lossy());

    run_in_sta(reveal, move || unsafe {
        let wide: Vec<u16> = std::ffi::OsStr::new(&clean).encode_wide().chain(Some(0)).collect();
        let open_w: Vec<u16> = "open\0".encode_utf16().collect();

        if reveal {
            let full_pidl = ILCreateFromPathW(wide.as_ptr());
            if full_pidl.is_null() {
                if try_open_parent_dir(&clean, &open_w) {
                    return Ok(());
                }
                let cause = format!("unable to locate {clean}");
                return Err(AppError::i18n(
                    "fs.revealFailed",
                    format!("Failed to reveal in file manager: {cause}"),
                )
                .param("cause", cause)
                .into());
            }
            // Keep `full_pidl` alive past `SHOpenFolderAndSelectItems`: `ILFindLastID` returns a pointer inside it.
            let _full_guard = PidlGuard(full_pidl);
            let parent_pidl = ILClone(full_pidl as *const _);
            let _parent_guard = PidlGuard(parent_pidl);

            let hr_sel = if !parent_pidl.is_null() && ILRemoveLastID(parent_pidl) != 0 {
                let child_pidl = ILFindLastID(full_pidl as *const _);
                if !child_pidl.is_null() && (*child_pidl).mkid.cb != 0 {
                    // Explicit `(parent, cidl=1, [child])` avoids `cidl=0` ambiguity on SFGAO_FOLDER archives (`.zip`/`.7z`/`.rar`) and directories.
                    let child_ptr = child_pidl as *const ITEMIDLIST;
                    SHOpenFolderAndSelectItems(parent_pidl as *const _, 1, &child_ptr, 0)
                } else {
                    SHOpenFolderAndSelectItems(full_pidl as *const _, 0, std::ptr::null(), 0)
                }
            } else {
                SHOpenFolderAndSelectItems(full_pidl as *const _, 0, std::ptr::null(), 0)
            };

            if hr_sel < 0 {
                // Fallback: open the containing folder directly if item selection fails, preserving original HRESULT on failure.
                if try_open_parent_dir(&clean, &open_w) {
                    return Ok(());
                }
                let cause = format!("0x{:08x}", hr_sel as u32);
                return Err(AppError::i18n(
                    "fs.revealFailed",
                    format!("Failed to reveal in file manager: {cause}"),
                )
                .param("cause", cause)
                .into());
            }
            return Ok(());
        }

        let rc = ShellExecuteW(
            std::ptr::null_mut(),
            open_w.as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        ) as isize;
        if rc <= 32 {
            let cause = format!("Win32 ShellExecuteW code {rc}");
            return Err(AppError::i18n(
                "fs.openFailed",
                format!("Failed to open path: {cause}"),
            )
            .param("cause", cause)
            .into());
        }
        Ok(())
    })
}

/// Open with the system default program, or reveal in the file manager (local clients only)
pub fn open_native(path: &str, reveal: bool) -> Result<Value> {
    let p = crate::paths::expand(path);
    if !p.exists() {
        return Err(AppError::coded(
            error_codes::NOT_FOUND,
            "fs.notFound",
            format!("Path not found: {}", p.display()),
        )
        .param("path", p.display().to_string())
        .into());
    }
    #[cfg(windows)]
    {
        open_native_windows(&p, reveal)?;
        return Ok(Value::Null);
    }
    #[cfg(target_os = "macos")]
    {
        let abs = std::fs::canonicalize(&p).unwrap_or(p);
        let mut cmd = std::process::Command::new("/usr/bin/open");
        if reveal {
            cmd.arg("-R");
        }
        cmd.arg("--").arg(&abs);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        let out = cmd.output().map_err(|e| {
            let key = if reveal { "fs.revealFailed" } else { "fs.openFailed" };
            let msg = if reveal {
                format!("Failed to reveal in file manager: {e}")
            } else {
                format!("Failed to open path: {e}")
            };
            AppError::i18n(key, msg).param("cause", e.to_string())
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let cause = if stderr.is_empty() { out.status.to_string() } else { stderr };
            let key = if reveal { "fs.revealFailed" } else { "fs.openFailed" };
            let msg = if reveal {
                format!("Failed to reveal in file manager: {cause}")
            } else {
                format!("Failed to open path: {cause}")
            };
            return Err(AppError::i18n(key, msg).param("cause", cause).into());
        }
        Ok(Value::Null)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(if reveal { p.parent().unwrap_or(&p) } else { &p });
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn().map_err(|e| {
            let key = if reveal { "fs.revealFailed" } else { "fs.openFailed" };
            let msg = if reveal {
                format!("Failed to reveal in file manager: {e}")
            } else {
                format!("Failed to open path: {e}")
            };
            AppError::i18n(key, msg).param("cause", e.to_string())
        })?;
        Ok(Value::Null)
    }
}

/// Options for [`grep`] / [`replace`]. include / exclude are comma-separated globs (VS Code's "files to include / exclude")
#[derive(Default)]
pub struct GrepOpts {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub include: String,
    pub exclude: String,
    /// Only these files (relative, /-separated): VS Code's "search only in open editors"
    pub paths: Option<Vec<String>>,
    /// Replacement text: grep then also returns what each match would become
    pub replace: Option<String>,
    pub preserve_case: bool,
    /// Optional unsaved draft overrides keyed by repo-relative /-separated path
    pub overrides: HashMap<String, String>,
}

/// Turn "a, b" into one regex over /-separated relative paths, following VS Code's search globs: `*` `?` stay
/// within a path segment, `**` crosses them, `{a,b}` alternates, `[..]` is a class. A pattern starting with `/` or `./`
/// is anchored at the root, anything else may match at any depth; a match on a folder also covers everything inside it
pub(crate) fn glob_set(list: &str) -> Result<Option<regex::Regex>> {
    let mut alts = vec![];
    for pat in split_globs(list) {
        let anchored = pat.starts_with('/') || pat.starts_with("./");
        let pat = pat.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
        if pat.is_empty() {
            continue;
        }
        let mut re = String::from(if anchored { "" } else { "(?:.*/)?" });
        let cs: Vec<char> = pat.chars().collect();
        let mut i = 0;
        let mut depth = 0;
        while i < cs.len() {
            match cs[i] {
                '*' if cs.get(i + 1) == Some(&'*') => {
                    i += 1;
                    if cs.get(i + 1) == Some(&'/') {
                        i += 1;
                        re.push_str("(?:.*/)?");
                    } else {
                        re.push_str(".*");
                    }
                }
                '*' => re.push_str("[^/]*"),
                '?' => re.push_str("[^/]"),
                '{' => {
                    depth += 1;
                    re.push_str("(?:");
                }
                '}' if depth > 0 => {
                    depth -= 1;
                    re.push(')');
                }
                ',' if depth > 0 => re.push('|'),
                '[' => match cs[i + 1..].iter().position(|&c| c == ']') {
                    Some(n) if n > 0 => {
                        let body: String = cs[i + 1..i + 1 + n].iter().collect();
                        let body = body.replacen('!', "^", usize::from(body.starts_with('!')));
                        re.push('[');
                        re.push_str(&body.replace('\\', "\\\\"));
                        re.push(']');
                        i += n + 1;
                    }
                    _ => re.push_str("\\["),
                },
                c => re.push_str(&regex::escape(&c.to_string())),
            }
            i += 1;
        }
        for _ in 0..depth {
            re.push(')');
        }
        alts.push(format!("(?:{re})"));
    }
    if alts.is_empty() {
        return Ok(None);
    }
    let src = format!("^(?:{})(?:/.*)?$", alts.join("|"));
    // Windows and default macOS APFS paths are case-insensitive, so match globs accordingly
    let re = regex::RegexBuilder::new(&src)
        .case_insensitive(cfg!(any(windows, target_os = "macos")))
        .build()
        .map_err(|e| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidGlob",
                format!("Invalid file pattern: {e}"),
            )
            .param("cause", e.to_string())
        })?;
    Ok(Some(re))
}

/// Split on commas that aren't inside {..}
fn split_globs(list: &str) -> Vec<&str> {
    let (mut out, mut depth, mut from) = (vec![], 0i32, 0);
    for (i, c) in list.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth <= 0 => {
                out.push(list[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(list[from..].trim());
    out.retain(|s| !s.is_empty());
    out
}

/// Compiled query shared by search and replace, so both see exactly the same matches
struct Matcher {
    re: regex::Regex,
    whole_word: bool,
    /// Replacement pattern (regex mode expands $1 etc.)
    replace: Option<Vec<Piece>>,
    preserve_case: bool,
}

impl Matcher {
    fn new(query: &str, o: &GrepOpts) -> Result<Self> {
        let src = if o.regex { query.to_string() } else { regex::escape(query) };
        let re = regex::RegexBuilder::new(&src)
            .case_insensitive(!o.case_sensitive)
            .size_limit(1 << 22)
            .build()
            .map_err(|e| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "fs.invalidRegex",
                    format!("Invalid regular expression: {e}"),
                )
                .param("cause", e.to_string())
            })?;
        let replace = o.replace.as_deref().map(|r| if o.regex { parse_replace(r) } else { vec![Piece::Text(r.to_string())] });
        Ok(Self { re, whole_word: o.whole_word, replace, preserve_case: o.preserve_case })
    }

    /// Streaming non-empty matches in one line (a pattern like `a*` matches the empty string everywhere). Whole word:
    /// the characters next to the match must not be letters, digits or _ (checked here, since regex has no lookaround)
    fn iter_captures<'a>(&'a self, line: &'a str) -> impl Iterator<Item = regex::Captures<'a>> + 'a {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        self.re.captures_iter(line).filter(move |c| {
            let m = c.get(0).unwrap();
            !m.is_empty()
                && (!self.whole_word
                    || (!line[..m.start()].chars().next_back().is_some_and(is_word)
                        && !line[m.end()..].chars().next().is_some_and(is_word)))
        })
    }

    /// Streaming match byte ranges without capture allocation when replacement templates aren't used
    fn iter_ranges<'a>(&'a self, line: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        self.re.find_iter(line).filter_map(move |m| {
            (!m.is_empty()
                && (!self.whole_word
                    || (!line[..m.start()].chars().next_back().is_some_and(is_word)
                        && !line[m.end()..].chars().next().is_some_and(is_word))))
            .then_some((m.start(), m.end()))
        })
    }

    fn replacement(&self, c: &regex::Captures) -> String {
        let Some(pieces) = &self.replace else { return String::new() };
        let out = expand(pieces, c);
        if self.preserve_case {
            preserve_case(c.get(0).unwrap().as_str(), &out)
        } else {
            out
        }
    }
}

/// Parsed replacement pattern
#[derive(Debug, PartialEq)]
enum Piece {
    Text(String),
    Group(usize),
    /// \u \l (next character), \U \L (until \E), \E
    Case(char),
}

/// VS Code's replace syntax in regex mode: $0 / $& whole match, $1..$99 groups, $$ a literal $, \n \t \\ escapes,
/// and \u \l \U \L \E to change case
fn parse_replace(r: &str) -> Vec<Piece> {
    let mut out = vec![];
    let mut text = String::new();
    let cs: Vec<char> = r.chars().collect();
    let mut i = 0;
    let flush = |text: &mut String, out: &mut Vec<Piece>| {
        if !text.is_empty() {
            out.push(Piece::Text(std::mem::take(text)));
        }
    };
    while i < cs.len() {
        match (cs[i], cs.get(i + 1).copied()) {
            ('$', Some('$')) => {
                text.push('$');
                i += 2;
            }
            ('$', Some('&')) => {
                flush(&mut text, &mut out);
                out.push(Piece::Group(0));
                i += 2;
            }
            ('$', Some(d)) if d.is_ascii_digit() => {
                let mut n = d.to_digit(10).unwrap() as usize;
                i += 2;
                if let Some(d2) = cs.get(i).and_then(|c| c.to_digit(10)) {
                    n = n * 10 + d2 as usize;
                    i += 1;
                }
                flush(&mut text, &mut out);
                out.push(Piece::Group(n));
            }
            ('\\', Some(e @ ('n' | 't' | '\\'))) => {
                text.push(match e {
                    'n' => '\n',
                    't' => '\t',
                    _ => '\\',
                });
                i += 2;
            }
            ('\\', Some(c @ ('u' | 'l' | 'U' | 'L' | 'E'))) => {
                flush(&mut text, &mut out);
                out.push(Piece::Case(c));
                i += 2;
            }
            (c, _) => {
                text.push(c);
                i += 1;
            }
        }
    }
    flush(&mut text, &mut out);
    out
}

fn expand(pieces: &[Piece], c: &regex::Captures) -> String {
    let mut out = String::new();
    let (mut once, mut span) = (None::<char>, None::<char>);
    for p in pieces {
        let s = match p {
            Piece::Text(t) => t.clone(),
            // A group number the pattern doesn't have stays as written, as in VS Code
            Piece::Group(n) if *n < c.len() => c.get(*n).map_or(String::new(), |m| m.as_str().to_string()),
            Piece::Group(n) => format!("${n}"),
            Piece::Case('E') => {
                span = None;
                continue;
            }
            Piece::Case(k @ ('U' | 'L')) => {
                span = Some(*k);
                continue;
            }
            Piece::Case(k) => {
                once = Some(*k);
                continue;
            }
        };
        let mut s = match span {
            Some('U') => s.to_uppercase(),
            Some('L') => s.to_lowercase(),
            _ => s,
        };
        if let Some(k) = once.take() {
            let mut it = s.chars();
            if let Some(f) = it.next() {
                let f: String = if k == 'u' { f.to_uppercase().collect() } else { f.to_lowercase().collect() };
                s = f + it.as_str();
            }
        }
        out.push_str(&s);
    }
    out
}

/// VS Code's "preserve case": follow the matched text's case (ALL CAPS, all lower, Capitalized; for words joined by - or _,
/// each part is capitalized when the match's parts are)
fn preserve_case(matched: &str, rep: &str) -> String {
    if rep.is_empty() {
        return String::new();
    }
    let has_letter = |s: &str| s.chars().any(char::is_alphabetic);
    if has_letter(matched) && matched == matched.to_uppercase() {
        return rep.to_uppercase();
    }
    if has_letter(matched) && matched == matched.to_lowercase() {
        return rep.to_lowercase();
    }
    let cap = |w: &str| {
        let mut it = w.chars();
        it.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + it.as_str())
    };
    if matched.chars().next().is_some_and(char::is_uppercase) {
        for sep in ['-', '_'] {
            let (m, r): (Vec<&str>, Vec<&str>) = (matched.split(sep).collect(), rep.split(sep).collect());
            if m.len() > 1 && m.len() == r.len() {
                return r
                    .iter()
                    .zip(&m)
                    .map(|(r, m)| if m.chars().next().is_some_and(char::is_uppercase) { cap(r) } else { r.to_string() })
                    .collect::<Vec<_>>()
                    .join(&sep.to_string());
            }
        }
        return cap(rep);
    }
    rep.to_string()
}

/// Lines with their byte offsets, numbered the same way as str::lines (a trailing \r is not part of the line)
fn line_spans(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    text.split_inclusive('\n').map(move |l| {
        let start = at;
        at += l.len();
        let l = l.strip_suffix('\n').unwrap_or(l);
        (start, l.strip_suffix('\r').unwrap_or(l))
    })
}

fn is_safe_rel_path(r: &str) -> bool {
    if r.is_empty() || r.contains('\0') {
        return false;
    }
    if r.split(['/', '\\']).any(|c| c == "..") {
        return false;
    }
    if r.as_bytes().get(1) == Some(&b':') || r.starts_with(['/', '\\']) {
        return false;
    }
    let p = Path::new(r);
    if p.is_absolute() {
        return false;
    }
    !p.components().any(|c| {
        matches!(
            c,
            std::path::Component::Prefix(_)
                | std::path::Component::RootDir
                | std::path::Component::ParentDir
        )
    })
}

fn files_in(dir: &Path, o: &GrepOpts) -> Result<Vec<String>> {
    let include = glob_set(&o.include)?;
    let exclude = glob_set(&o.exclude)?;
    let mut files = match &o.paths {
        Some(p) => p.iter().filter(|r| is_safe_rel_path(r)).cloned().collect(),
        None => file_list(dir).as_ref().clone(),
    };
    files.retain(|rel| !include.as_ref().is_some_and(|g| !g.is_match(rel)) && !exclude.as_ref().is_some_and(|g| g.is_match(rel)));
    Ok(files)
}

/// Content search: under root (git ls-files in a git repo), find lines matching query file by file.
/// The query is literal text unless `regex` is set; matching is per line. Skips binaries and files over 2MB.
/// Each hit is a line: text holds up to 300 characters starting at offset, col/len are the first match within text,
/// and matches lists every match as [column in the line, length, matched text, replacement?] (columns in characters).
/// stat gives [modified, size] per file with hits, which replace uses to make sure the file hasn't changed since.
/// Stops after limit matches
pub fn grep(root: &str, query: &str, o: &GrepOpts, limit: usize) -> Result<Value> {
    let dir = crate::paths::expand(root);
    if !dir.is_dir() {
        return Err(dir_not_found(&dir));
    }
    if query.is_empty() {
        return Ok(json!({ "hits": [], "truncated": false, "files": 0 }));
    }
    let m = Matcher::new(query, o)?;
    let files = files_in(&dir, o)?;
    let dir_canon = std::fs::canonicalize(&dir)?;
    let started = std::time::Instant::now();
    let mut hits = vec![];
    let mut stat = serde_json::Map::new();
    let mut matched_files = 0usize;
    let mut count = 0usize;
    let mut truncated = false;
    'files: for rel in files.iter() {
        // Don't let a single search hang for too long when there are many files
        if started.elapsed() > std::time::Duration::from_secs(8) {
            truncated = true;
            break;
        }
        let meta_owned;
        let text_owned: Cow<'_, str>;
        if let Some(ov) = o.overrides.get(rel.as_str()) {
            meta_owned = None;
            text_owned = Cow::Borrowed(ov.as_str());
        } else {
            if !is_safe_rel_path(rel) {
                continue;
            }
            let full = dir.join(rel);
            let Ok(full_c) = std::fs::canonicalize(&full) else { continue };
            if !full_c.starts_with(&dir_canon) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&full_c) else { continue };
            if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let Ok(buf) = std::fs::read(&full_c) else { continue };
            if buf.iter().take(8000).any(|&b| b == 0) {
                continue;
            }
            meta_owned = Some(meta);
            text_owned = Cow::Owned(String::from_utf8_lossy(&buf).into_owned());
        }
        let text: &str = &text_owned;
        // Only prefilter literal queries against the whole buffer: regex queries use per-line ^/$ after stripping \r
        if !o.regex && !m.re.is_match(text) {
            continue;
        }
        let mut any = false;
        for (i, (_, line)) in line_spans(text).enumerate() {
            if (i & 255) == 0 && started.elapsed() > std::time::Duration::from_secs(8) {
                truncated = true;
                if any {
                    matched_files += 1;
                    if let Some(meta) = meta_owned.as_ref() {
                        stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
                    }
                }
                break 'files;
            }
            let mut list: Vec<Value> = vec![];
            let mut first: Option<(usize, usize)> = None;
            let mut prev_byte = 0usize;
            let mut prev_char = 0usize;
            let mut hit_budget = false;
            if m.replace.is_some() {
                for (idx, c) in m.iter_captures(line).enumerate() {
                    if (idx & 1023) == 1023 && started.elapsed() > std::time::Duration::from_secs(8) {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                    let g = c.get(0).unwrap();
                    let col = prev_char + line[prev_byte..g.start()].chars().count();
                    let mlen = g.as_str().chars().count();
                    prev_byte = g.end();
                    prev_char = col + mlen;
                    if first.is_none() {
                        first = Some((col, mlen));
                    }
                    list.push(json!([col, mlen, g.as_str(), m.replacement(&c)]));
                    count += 1;
                    if count >= limit {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                }
            } else {
                for (idx, (s, e)) in m.iter_ranges(line).enumerate() {
                    if (idx & 1023) == 1023 && started.elapsed() > std::time::Duration::from_secs(8) {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                    let slice = &line[s..e];
                    let col = prev_char + line[prev_byte..s].chars().count();
                    let mlen = slice.chars().count();
                    prev_byte = e;
                    prev_char = col + mlen;
                    if first.is_none() {
                        first = Some((col, mlen));
                    }
                    list.push(json!([col, mlen, slice]));
                    count += 1;
                    if count >= limit {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                }
            }
            let Some((ch, first_len)) = first else {
                if hit_budget {
                    if any {
                        matched_files += 1;
                        if let Some(meta) = meta_owned.as_ref() {
                            stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
                        }
                    }
                    break 'files;
                }
                continue;
            };
            // When the match is far into the line, cut off the beginning so the match stays visible
            let start = ch.saturating_sub(60);
            let shown: String = line.chars().skip(start).take(300).collect();
            hits.push(json!({
                "path": rel,
                "line": i + 1,
                "col": ch - start,
                "len": first_len.min(300usize.saturating_sub(ch - start)),
                "offset": start,
                "text": shown,
                "matches": list,
            }));
            any = true;
            if hit_budget || count >= limit {
                truncated = true;
                matched_files += 1;
                if let Some(meta) = meta_owned.as_ref() {
                    stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
                }
                break 'files;
            }
        }
        if any {
            matched_files += 1;
            if let Some(meta) = meta_owned.as_ref() {
                stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
            }
        }
    }
    Ok(json!({ "hits": hits, "truncated": truncated, "files": matched_files, "stat": stat }))
}

/// One file to replace in
pub struct ReplaceFile {
    /// Relative to root, /-separated
    pub path: String,
    /// [modified, size] seen by grep: if the file changed since, it's skipped rather than overwritten
    pub stat: Option<(i64, u64)>,
    /// Matches to replace as (line, column in characters); None means every match
    pub only: Option<Vec<(usize, usize)>>,
    /// Text to work on instead of the file on disk (the editor's unsaved draft); never written
    pub content: Option<String>,
}

/// Replace matches of query in the given files, as VS Code's search does: only the listed results are replaced.
/// Line endings, BOM and everything outside the matches stay byte for byte. dry_run only returns the new text.
/// Returns per file {path, abs, count, before (when written and under 1MB, for undo), after (dry run), modified, size}
/// plus skipped [{path, reason}]
pub fn replace(root: &str, query: &str, o: &GrepOpts, files: &[ReplaceFile], dry_run: bool) -> Result<Value> {
    let dir = crate::paths::expand(root);
    if !dir.is_dir() {
        return Err(dir_not_found(&dir));
    }
    if query.is_empty() || o.replace.is_none() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.missingQueryOrReplace",
            "Search query or replacement text is required",
        )
        .into());
    }
    let m = Matcher::new(query, o)?;
    let dir_canon = std::fs::canonicalize(&dir)?;
    let (mut done, mut skipped) = (vec![], vec![]);
    let mut skip = |path: &str, reason: &str, detail: Option<ErrorDetail>| {
        let mut obj = json!({ "path": path, "reason": reason });
        if let Some(d) = detail {
            obj["reasonDetail"] = json!(d);
        }
        skipped.push(obj);
    };
    for f in files {
        if !is_safe_rel_path(&f.path) {
            skip(&f.path, "Invalid path", Some(ErrorDetail::new("fs.invalidPath")));
            continue;
        }
        let full = dir.join(&f.path);
        let target_path = if f.content.is_some() {
            full.clone()
        } else {
            let Ok(full_c) = std::fs::canonicalize(&full) else {
                skip(&f.path, "File not found", Some(ErrorDetail::new("fs.replaceNotFound")));
                continue;
            };
            if !full_c.starts_with(&dir_canon) {
                skip(&f.path, "Invalid path", Some(ErrorDetail::new("fs.invalidPath")));
                continue;
            }
            full_c
        };
        let text = match &f.content {
            Some(t) => t.clone(),
            None => {
                let Ok(meta) = std::fs::metadata(&target_path) else {
                    skip(&f.path, "File not found", Some(ErrorDetail::new("fs.replaceNotFound")));
                    continue;
                };
                if f.stat.is_some_and(|(t, n)| t != mtime(&meta) || n != meta.len()) {
                    skip(
                        &f.path,
                        "File was modified after search",
                        Some(ErrorDetail::new("fs.modifiedAfterSearch")),
                    );
                    continue;
                }
                if meta.len() > 2 * 1024 * 1024 {
                    skip(&f.path, "File exceeds 2MB", Some(ErrorDetail::new("fs.fileExceeds2Mb")));
                    continue;
                }
                let Ok(buf) = std::fs::read(&target_path) else {
                    skip(&f.path, "Failed to read file", Some(ErrorDetail::new("fs.readFailed")));
                    continue;
                };
                match String::from_utf8(buf) {
                    Ok(t) if !t.as_bytes().iter().take(8000).any(|&b| b == 0) => t,
                    _ => {
                        skip(
                            &f.path,
                            "Not valid UTF-8 text",
                            Some(ErrorDetail::new("fs.notUtf8Text")),
                        );
                        continue;
                    }
                }
            }
        };
        let only_set: Option<HashSet<(usize, usize)>> = f.only.as_ref().map(|v| v.iter().copied().collect());
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        let mut count = 0;
        for (i, (at, line)) in line_spans(&text).enumerate() {
            let mut prev_byte = 0usize;
            let mut prev_char = 0usize;
            for c in m.iter_captures(line) {
                let g = c.get(0).unwrap();
                if let Some(only) = &only_set {
                    let col = prev_char + line[prev_byte..g.start()].chars().count();
                    prev_byte = g.start();
                    prev_char = col;
                    if !only.contains(&(i + 1, col)) {
                        continue;
                    }
                }
                out.push_str(&text[last..at + g.start()]);
                out.push_str(&m.replacement(&c));
                last = at + g.end();
                count += 1;
            }
        }
        out.push_str(&text[last..]);
        // Asked-for matches that are no longer there: the file or draft changed since search
        if only_set.as_ref().is_some_and(|o| o.len() != count) {
            skip(
                &f.path,
                "File was modified after search",
                Some(ErrorDetail::new("fs.modifiedAfterSearch")),
            );
            continue;
        }
        let abs = strip_verbatim(&target_path.display().to_string());
        if dry_run || f.content.is_some() {
            done.push(json!({ "path": f.path, "abs": abs, "count": count, "before": text, "after": out }));
            continue;
        }
        if count == 0 {
            continue;
        }
        let (t, n) = match f.stat {
            Some(s) => (Some(s.0), Some(s.1)),
            None => (None, None),
        };
        match write(&abs, &out, t, n, false) {
            Ok(r) => done.push(json!({
                "path": f.path,
                "abs": abs,
                "count": count,
                "before": if text.len() <= 2 * 1024 * 1024 { Some(text) } else { None },
                "modified": r["modified"],
                "size": r["size"],
            })),
            Err(e) => {
                let detail = e.downcast_ref::<AppError>().and_then(|ae| ae.detail.clone());
                skip(&f.path, &e.to_string(), detail);
            }
        }
    }
    Ok(json!({ "files": done, "skipped": skipped }))
}

fn mtime(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Write a file. expect_modified / expect_size are the modification time and size seen when reading: if either differs, someone
/// (e.g. the agent) changed it in between, so refuse to overwrite. Comparing mtime alone misses changes within the same millisecond, or changes where a tool preserved mtime
pub fn write(
    path: &str,
    content: &str,
    expect_modified: Option<i64>,
    expect_size: Option<u64>,
    create_only: bool,
) -> Result<Value> {
    let p = crate::paths::expand(path);
    if create_only {
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            return Err(is_directory_err());
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(mut f) => {
                f.write_all(content.as_bytes())?;
                drop(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::metadata(&p).is_ok_and(|m| m.is_dir()) {
                    return Err(is_directory_err());
                }
                return Err(AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "fs.alreadyExists",
                    "A file with the same name already exists",
                )
                .into());
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        match std::fs::metadata(&p) {
            Ok(m) if m.is_dir() => return Err(is_directory_err()),
            Ok(_) => {
                let mut f = std::fs::OpenOptions::new().write(true).open(&p)?;
                let m = f.metadata()?;
                let changed = expect_modified.is_some_and(|t| mtime(&m) != t)
                    || expect_size.is_some_and(|n| m.len() != n);
                if changed {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "fs.modifiedConflict",
                        "File was modified on disk after it was opened; reload before saving",
                    )
                    .into());
                }
                f.set_len(0)?;
                f.write_all(content.as_bytes())?;
                drop(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if expect_modified.is_some() || expect_size.is_some() {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "fs.modifiedConflict",
                        "File was modified on disk after it was opened; reload before saving",
                    )
                    .into());
                }
                let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&p)?;
                f.write_all(content.as_bytes())?;
                drop(f);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let m = std::fs::metadata(&p)?;
    Ok(json!({ "path": p.display().to_string(), "size": m.len(), "modified": mtime(&m) }))
}

fn ensure_ipynb_path(p: &Path) -> Result<()> {
    let ok = p
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ipynb"));
    if !ok {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebookPath",
            "Path must have a .ipynb extension",
        )
        .into());
    }
    Ok(())
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn notebook_etag(mod_ms: i64, bytes: &[u8]) -> String {
    let full = sha256_hex_bytes(bytes);
    format!("{mod_ms}:{}", &full[..16])
}

fn sanitize_output_ref_key(key: &str) -> String {
    key.replace(['/', '+'], "_")
}

fn notebook_conflict(msg: &'static str) -> anyhow::Error {
    AppError::coded(error_codes::CONFLICT, "fs.modifiedConflict", msg).into()
}

fn notebook_invalid_ref_err() -> anyhow::Error {
    AppError::coded(
        error_codes::CONFLICT,
        "fs.invalidNotebook",
        "Unresolved or invalid notebook output reference; reload before saving",
    )
    .into()
}

fn notebook_too_large_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.notebookTooLarge",
        "Notebook exceeds the 20MB size limit",
    )
    .param("limitMb", 20)
    .into()
}

fn notebook_output_too_large_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.notebookOutputTooLarge",
        "Notebook output exceeds the 10MB size limit",
    )
    .param("limitMb", 10)
    .into()
}

fn notebook_non_regular_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.invalidPath",
        "Notebook path must be a regular file",
    )
    .into()
}

/// Resolve an existing notebook path: dereference symlinks (rejecting dangling symlinks and
/// non-`.ipynb` targets) and reject directories or non-regular files (such as FIFOs or devices)
/// before opening so `spawn_blocking` cannot hang.
fn resolve_existing_notebook_path(p: &Path) -> Result<std::path::PathBuf> {
    let sym_meta = std::fs::symlink_metadata(p).map_err(|e| map_not_found(p, e))?;
    if sym_meta.file_type().is_symlink() {
        let resolved = std::fs::canonicalize(p).map_err(|e| map_not_found(p, e))?;
        ensure_ipynb_path(&resolved)?;
        let target_meta = std::fs::symlink_metadata(&resolved).map_err(|e| map_not_found(&resolved, e))?;
        if target_meta.is_dir() {
            return Err(is_directory_err());
        }
        if !target_meta.is_file() {
            return Err(notebook_non_regular_err());
        }
        return Ok(resolved);
    }
    if sym_meta.is_dir() {
        return Err(is_directory_err());
    }
    if !sym_meta.is_file() {
        return Err(notebook_non_regular_err());
    }
    Ok(p.to_path_buf())
}

fn read_notebook_bytes(p: &Path) -> Result<(Vec<u8>, std::fs::Metadata, std::path::PathBuf)> {
    let target = resolve_existing_notebook_path(p)?;
    let f = match std::fs::File::open(&target) {
        Ok(f) => f,
        Err(e) => {
            if std::fs::metadata(&target).is_ok_and(|m| m.is_dir()) {
                return Err(is_directory_err());
            }
            return Err(map_not_found(&target, e));
        }
    };
    let meta = f.metadata()?;
    if meta.is_dir() {
        return Err(is_directory_err());
    }
    if !meta.is_file() {
        return Err(notebook_non_regular_err());
    }
    if meta.len() > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(MAX_NOTEBOOK_READ + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }
    Ok((buf, meta, target))
}

fn parse_notebook_json(bytes: &[u8]) -> Result<Value> {
    let doc: Value = serde_json::from_slice(bytes).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebook",
            format!("Invalid .ipynb JSON: {e}"),
        )
    })?;
    if !doc.is_object() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebook",
            "Invalid .ipynb JSON: expected top-level object",
        )
        .into());
    }
    Ok(doc)
}

fn is_yi_output_ref(v: &Value) -> Option<&Value> {
    let obj = v.as_object()?;
    (obj.len() == 1).then(|| obj.get("__yiOutputRef")).flatten()
}

fn value_contains_yi_output_ref(v: &Value) -> bool {
    match v {
        Value::Object(map) => {
            if map.contains_key("__yiOutputRef") {
                return true;
            }
            map.values().any(value_contains_yi_output_ref)
        }
        Value::Array(arr) => arr.iter().any(value_contains_yi_output_ref),
        _ => false,
    }
}

/// Check strictly within `cells[*].outputs[*]` whether any `__yiOutputRef` placeholder is present.
fn has_yi_output_ref_in_outputs(doc: &Value) -> bool {
    let Some(cells) = doc.get("cells").and_then(Value::as_array) else {
        return false;
    };
    for cell in cells {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        if outputs.iter().any(value_contains_yi_output_ref) {
            return true;
        }
    }
    false
}

fn visit_notebook_outputs<F>(doc: &Value, mut f: F)
where
    F: FnMut(String, String, &Value),
{
    let Some(cells) = doc.get("cells").and_then(Value::as_array) else {
        return;
    };
    for (ci, cell) in cells.iter().enumerate() {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        for (oi, output) in outputs.iter().enumerate() {
            if let Some(data) = output.get("data").and_then(Value::as_object) {
                for (mime, val) in data {
                    let safe = sanitize_output_ref_key(mime);
                    let ref_id = format!("c{ci}-o{oi}-{safe}");
                    f(ref_id, mime.clone(), val);
                }
            }
            let out_type = output.get("output_type").and_then(Value::as_str).unwrap_or("");
            if out_type == "stream" {
                if let Some(val) = output.get("text").filter(|v| !v.is_null()) {
                    let stream_name = output
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("stdout");
                    let kind = format!("stream/{stream_name}");
                    let safe = sanitize_output_ref_key(&kind);
                    let ref_id = format!("c{ci}-o{oi}-{safe}");
                    f(ref_id, kind, val);
                }
            } else if out_type == "error" {
                if let Some(val) = output.get("traceback").filter(|v| !v.is_null()) {
                    let kind = "error/traceback".to_string();
                    let safe = sanitize_output_ref_key(&kind);
                    let ref_id = format!("c{ci}-o{oi}-{safe}");
                    f(ref_id, kind, val);
                }
            }
        }
    }
}

fn detach_notebook_outputs(doc: &mut Value, threshold: usize) -> Result<usize> {
    let mut detached = 0usize;
    let Some(cells) = doc.get_mut("cells").and_then(Value::as_array_mut) else {
        return Ok(0);
    };
    for (ci, cell) in cells.iter_mut().enumerate() {
        let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
            continue;
        };
        for (oi, output) in outputs.iter_mut().enumerate() {
            let Some(out_obj) = output.as_object_mut() else {
                continue;
            };
            if let Some(data) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                for (mime, val) in data.iter_mut() {
                    if is_yi_output_ref(val).is_some() {
                        continue;
                    }
                    let serialized = serde_json::to_vec(val)?;
                    if serialized.len() > threshold {
                        let safe = sanitize_output_ref_key(mime);
                        let ref_id = format!("c{ci}-o{oi}-{safe}");
                        let sha = sha256_hex_bytes(&serialized);
                        *val = json!({
                            "__yiOutputRef": {
                                "id": ref_id,
                                "mime": mime,
                                "bytes": serialized.len(),
                                "sha256": sha,
                            }
                        });
                        detached += 1;
                    }
                }
            }
            let out_type = out_obj
                .get("output_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if out_type == "stream" {
                let stream_name = out_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("stdout")
                    .to_string();
                if let Some(val) = out_obj
                    .get_mut("text")
                    .filter(|v| !v.is_null() && is_yi_output_ref(v).is_none())
                {
                    let serialized = serde_json::to_vec(val)?;
                    if serialized.len() > threshold {
                        let kind = format!("stream/{stream_name}");
                        let safe = sanitize_output_ref_key(&kind);
                        let ref_id = format!("c{ci}-o{oi}-{safe}");
                        let sha = sha256_hex_bytes(&serialized);
                        *val = json!({
                            "__yiOutputRef": {
                                "id": ref_id,
                                "mime": kind,
                                "bytes": serialized.len(),
                                "sha256": sha,
                            }
                        });
                        detached += 1;
                    }
                }
            } else if out_type == "error" {
                if let Some(val) = out_obj
                    .get_mut("traceback")
                    .filter(|v| !v.is_null() && is_yi_output_ref(v).is_none())
                {
                    let serialized = serde_json::to_vec(val)?;
                    if serialized.len() > threshold {
                        let kind = "error/traceback";
                        let safe = sanitize_output_ref_key(kind);
                        let ref_id = format!("c{ci}-o{oi}-{safe}");
                        let sha = sha256_hex_bytes(&serialized);
                        *val = json!({
                            "__yiOutputRef": {
                                "id": ref_id,
                                "mime": kind,
                                "bytes": serialized.len(),
                                "sha256": sha,
                            }
                        });
                        detached += 1;
                    }
                }
            }
        }
    }
    Ok(detached)
}

fn rehydrate_output_slot(
    val: &mut Value,
    by_id_sha: &HashMap<(String, String), (Value, usize)>,
    by_sha: &HashMap<String, (Value, usize)>,
    running_bytes: &mut usize,
) -> Result<()> {
    let (id, sha) = {
        let Some(ref_meta) = is_yi_output_ref(val) else {
            return Ok(());
        };
        let id = ref_meta
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let sha = ref_meta
            .get("sha256")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        (id, sha)
    };
    if id.is_empty() || sha.is_empty() {
        return Err(notebook_invalid_ref_err());
    }
    let found = by_id_sha
        .get(&(id, sha.clone()))
        .or_else(|| by_sha.get(&sha));
    match found {
        Some((raw, orig_bytes)) => {
            let placeholder_bytes = serde_json::to_vec(val).map(|v| v.len()).unwrap_or(0);
            let next_bytes = running_bytes
                .saturating_sub(placeholder_bytes)
                .saturating_add(*orig_bytes);
            if next_bytes as u64 > MAX_NOTEBOOK_READ {
                return Err(notebook_too_large_err());
            }
            *running_bytes = next_bytes;
            *val = raw.clone();
            Ok(())
        }
        None => Err(notebook_invalid_ref_err()),
    }
}

fn rehydrate_notebook_outputs(
    doc: &mut Value,
    by_id_sha: &HashMap<(String, String), (Value, usize)>,
    by_sha: &HashMap<String, (Value, usize)>,
    initial_bytes: usize,
) -> Result<()> {
    let mut running_bytes = initial_bytes;
    if let Some(cells) = doc.get_mut("cells").and_then(Value::as_array_mut) {
        for cell in cells.iter_mut() {
            let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
                continue;
            };
            for output in outputs.iter_mut() {
                let Some(out_obj) = output.as_object_mut() else {
                    continue;
                };
                if let Some(data) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                    for val in data.values_mut() {
                        rehydrate_output_slot(val, by_id_sha, by_sha, &mut running_bytes)?;
                    }
                }
                if let Some(val) = out_obj.get_mut("text") {
                    rehydrate_output_slot(val, by_id_sha, by_sha, &mut running_bytes)?;
                }
                if let Some(val) = out_obj.get_mut("traceback") {
                    rehydrate_output_slot(val, by_id_sha, by_sha, &mut running_bytes)?;
                }
            }
        }
    }
    if has_yi_output_ref_in_outputs(doc) {
        return Err(notebook_invalid_ref_err());
    }
    Ok(())
}

fn atomic_write_notebook(
    p: &Path,
    bytes: &[u8],
    preserve_perms: Option<&std::fs::Permissions>,
) -> Result<()> {
    #[cfg(not(unix))]
    let _ = preserve_perms;
    let parent = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    // Use a fixed-length temp filename to avoid ENAMETOOLONG on long notebook names.
    let tmp = parent.join(format!(".yi-nb-tmp.{}", uuid::Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if preserve_perms.is_some() {
            use std::os::unix::fs::OpenOptionsExt;
            // Create restricted before writing sensitive content, then restore original perms.
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        let _ = f.sync_all();
        #[cfg(unix)]
        if let Some(perms) = preserve_perms {
            f.set_permissions(perms.clone())?;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Read a `.ipynb` notebook (up to 20 MiB), detaching any cell output payload larger than
/// `max_inline_output_bytes` (default 128 KiB) into a `__yiOutputRef` placeholder.
/// Passing `Some(0)` disables detachment and returns the full raw JSON untouched.
pub fn read_notebook(path: &str, max_inline_output_bytes: Option<usize>) -> Result<Value> {
    let p = crate::paths::expand(path);
    ensure_ipynb_path(&p)?;
    let (bytes, meta, _) = read_notebook_bytes(&p)?;
    let mod_ms = mtime(&meta);
    let etag = notebook_etag(mod_ms, &bytes);
    let mut doc = parse_notebook_json(&bytes)?;
    let threshold = max_inline_output_bytes.unwrap_or(DEFAULT_INLINE_OUTPUT_BYTES);
    let detached_count = if threshold == 0 {
        0
    } else {
        detach_notebook_outputs(&mut doc, threshold)?
    };
    let content = if detached_count == 0 {
        String::from_utf8(bytes).map_err(|e| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidNotebook",
                format!("Invalid .ipynb UTF-8: {e}"),
            )
        })?
    } else {
        serde_json::to_string(&doc)?
    };
    Ok(json!({
        "path": p.display().to_string(),
        "size": meta.len(),
        "modified": mod_ms,
        "etag": etag,
        "content": content,
        "detachedCount": detached_count,
        "truncated": false,
    }))
}

/// Lazily fetch a single detached `.ipynb` output value by `ref_id`, enforcing optional `expected_etag`
/// and `expected_sha256` consistency checks and the 10 MiB single-output limit.
pub fn read_notebook_output(
    path: &str,
    ref_id: &str,
    expected_etag: Option<&str>,
    expected_sha256: Option<&str>,
) -> Result<Value> {
    let p = crate::paths::expand(path);
    ensure_ipynb_path(&p)?;
    let ref_id = ref_id.trim();
    let (bytes, meta, _) = read_notebook_bytes(&p)?;
    let disk_etag = notebook_etag(mtime(&meta), &bytes);
    let expected_etag = expected_etag.map(str::trim).filter(|e| !e.is_empty());
    let expected_sha = expected_sha256.map(str::trim).filter(|s| !s.is_empty());
    if expected_etag.is_some_and(|e| e != disk_etag) {
        return Err(notebook_conflict("Notebook changed on disk"));
    }
    let doc = parse_notebook_json(&bytes)?;
    let mut exact_match: Option<(String, Value, String, usize)> = None;
    let mut sha_fallback: Option<(String, Value, String, usize)> = None;
    let mut id_only_match: Option<(String, Value)> = None;
    visit_notebook_outputs(&doc, |id, mime, val| {
        if exact_match.is_some() || (expected_sha.is_none() && id_only_match.is_some()) {
            return;
        }
        if let Some(exp_sha) = expected_sha {
            if let Ok(serialized) = serde_json::to_vec(val) {
                let sha = sha256_hex_bytes(&serialized);
                if sha.eq_ignore_ascii_case(exp_sha) {
                    if id == ref_id {
                        exact_match = Some((mime, val.clone(), sha, serialized.len()));
                    } else if sha_fallback.is_none() {
                        sha_fallback = Some((mime, val.clone(), sha, serialized.len()));
                    }
                }
            }
        } else if id == ref_id {
            id_only_match = Some((mime, val.clone()));
        }
    });
    let (mime, value, sha, raw_len) = if expected_sha.is_some() {
        let Some(found) = exact_match.or(sha_fallback) else {
            return Err(notebook_conflict("Notebook output changed on disk"));
        };
        found
    } else {
        let Some((mime, value)) = id_only_match else {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "fs.notebookOutputNotFound",
                format!("Notebook output reference not found: {ref_id}"),
            )
            .param("refId", ref_id)
            .into());
        };
        let serialized = serde_json::to_vec(&value)?;
        let raw_len = serialized.len();
        let sha = sha256_hex_bytes(&serialized);
        (mime, value, sha, raw_len)
    };
    if raw_len > MAX_SINGLE_OUTPUT_BYTES {
        return Err(notebook_output_too_large_err());
    }
    Ok(json!({
        "refId": ref_id,
        "mime": mime,
        "value": value,
        "sha256": sha,
        "bytes": raw_len,
        "etag": disk_etag,
    }))
}

/// Atomically save a `.ipynb` notebook after checking `expected_etag` and losslessly rehydrating
/// any `__yiOutputRef` placeholders from the original on-disk notebook outputs.
pub fn write_notebook(path: &str, content: &str, expected_etag: Option<&str>) -> Result<Value> {
    let p = crate::paths::expand(path);
    ensure_ipynb_path(&p)?;
    if content.len() as u64 > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }
    let mut doc = parse_notebook_json(content.as_bytes())?;
    if !doc.get("cells").is_some_and(Value::is_array) {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebook",
            "Invalid .ipynb JSON: expected object with cells array",
        )
        .into());
    }

    let expected_etag = expected_etag.map(str::trim).filter(|e| !e.is_empty());
    let mut by_id_sha: HashMap<(String, String), (Value, usize)> = HashMap::new();
    let mut by_sha: HashMap<String, (Value, usize)> = HashMap::new();
    let (write_target, existing_perms) = match std::fs::symlink_metadata(&p) {
        Ok(_) => {
            let (disk_bytes, disk_meta, resolved_target) = read_notebook_bytes(&p)?;
            let disk_etag = notebook_etag(mtime(&disk_meta), &disk_bytes);
            if expected_etag.is_some_and(|e| e != disk_etag) {
                return Err(notebook_conflict("Notebook changed on disk"));
            }
            if let Ok(disk_doc) = parse_notebook_json(&disk_bytes) {
                visit_notebook_outputs(&disk_doc, |ref_id, _mime, val| {
                    if is_yi_output_ref(val).is_some() {
                        return;
                    }
                    if let Ok(serialized) = serde_json::to_vec(val) {
                        let byte_len = serialized.len();
                        let sha = sha256_hex_bytes(&serialized);
                        by_id_sha.insert((ref_id, sha.clone()), (val.clone(), byte_len));
                        by_sha.entry(sha).or_insert_with(|| (val.clone(), byte_len));
                    }
                });
            }
            (resolved_target, Some(disk_meta.permissions()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if expected_etag.is_some() {
                return Err(notebook_conflict("Notebook changed on disk"));
            }
            (p.clone(), None)
        }
        Err(e) => return Err(e.into()),
    };

    let rehydrated_text: Option<String> = if has_yi_output_ref_in_outputs(&doc) {
        rehydrate_notebook_outputs(&mut doc, &by_id_sha, &by_sha, content.len())?;
        let mut formatted = serde_json::to_string_pretty(&doc)?;
        formatted.push('\n');
        if formatted.len() as u64 > MAX_NOTEBOOK_READ {
            // Fall back to compact JSON so legitimate dense notebooks (e.g. GeoJSON/Plotly arrays)
            // don't exceed the 20 MiB limit solely due to pretty-printing whitespace.
            let mut compact = serde_json::to_string(&doc)?;
            compact.push('\n');
            formatted = compact;
        }
        Some(formatted)
    } else {
        None
    };
    let out_bytes = rehydrated_text
        .as_deref()
        .map(str::as_bytes)
        .unwrap_or_else(|| content.as_bytes());
    if out_bytes.len() as u64 > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }

    atomic_write_notebook(&write_target, out_bytes, existing_perms.as_ref())?;
    let new_meta = std::fs::metadata(&write_target)?;
    let new_mod = mtime(&new_meta);
    let new_etag = notebook_etag(new_mod, out_bytes);
    Ok(json!({
        "path": p.display().to_string(),
        "size": new_meta.len(),
        "modified": new_mod,
        "etag": new_etag,
    }))
}

/// Whether two paths name the same file on disk (not just equal strings)
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        }
    }
}

pub fn mkdir(path: &str) -> Result<Value> {
    let p = crate::paths::expand(path);
    if p.exists() {
        return Err(AppError::coded(
            error_codes::ALREADY_EXISTS,
            "fs.alreadyExists",
            "A file or folder with the same name already exists",
        )
        .into());
    }
    std::fs::create_dir_all(&p)?;
    Ok(json!({ "path": p.display().to_string() }))
}

pub fn rename(from: &str, to: &str) -> Result<Value> {
    let (a, b) = (crate::paths::expand(from), crate::paths::expand(to));
    // On case-insensitive file systems (Windows, macOS) readme.md -> README.md finds "itself" at the target
    if b.exists() && !same_file(&a, &b) {
        return Err(AppError::coded(
            error_codes::ALREADY_EXISTS,
            "fs.targetAlreadyExists",
            format!("Target already exists: {}", b.display()),
        )
        .param("path", b.display().to_string())
        .into());
    }
    std::fs::rename(&a, &b)?;
    Ok(json!({ "path": b.display().to_string() }))
}

fn is_symlink_or_reparse(m: &std::fs::Metadata) -> bool {
    if m.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn clear_readonly(p: &Path, m: &std::fs::Metadata) {
    let mut perms = m.permissions();
    if perms.readonly() {
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(p, perms);
    }
}

fn refuse_protected_dir(p: &Path) -> Result<()> {
    let canon = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if p.parent().is_none() || canon.parent().is_none() {
        return Err(AppError::forbidden(
            "fs.cannotDeleteRootOrHome",
            "Cannot delete system root or home directory",
        )
        .into());
    }
    if let Some(home) = dirs::home_dir() {
        if home.canonicalize().unwrap_or(home) == canon {
            return Err(AppError::forbidden(
                "fs.cannotDeleteRootOrHome",
                "Cannot delete system root or home directory",
            )
            .into());
        }
    }
    let paths_home = crate::paths::home();
    if paths_home.canonicalize().unwrap_or(paths_home) == canon {
        return Err(AppError::forbidden(
            "fs.cannotDeleteRootOrHome",
            "Cannot delete system root or home directory",
        )
        .into());
    }
    let yi_dir = crate::paths::base_dir();
    if yi_dir.canonicalize().unwrap_or(yi_dir) == canon {
        return Err(AppError::forbidden(
            "fs.cannotDeleteDataDir",
            "Cannot delete the Yi Console data directory",
        )
        .into());
    }
    Ok(())
}

fn remove_dir_all_safe(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            if let Ok(m) = std::fs::symlink_metadata(dir) {
                if !is_symlink_or_reparse(&m) {
                    clear_readonly(dir, &m);
                }
            }
            let mut stack = vec![dir.to_path_buf()];
            while let Some(cur) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&cur) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let ep = entry.path();
                    let Ok(em) = std::fs::symlink_metadata(&ep) else {
                        continue;
                    };
                    if is_symlink_or_reparse(&em) {
                        continue;
                    }
                    clear_readonly(&ep, &em);
                    if em.is_dir() {
                        stack.push(ep);
                    }
                }
            }
            std::fs::remove_dir_all(dir)
        }
        Err(e) => Err(e),
    }
}

/// Delete a file, symlink, empty folder, or (when `recursive` is true) a folder and all of its contents
pub fn delete(path: &str, recursive: bool) -> Result<Value> {
    let p = crate::paths::expand(path);
    let m = std::fs::symlink_metadata(&p).map_err(|e| map_not_found(&p, e))?;
    if is_symlink_or_reparse(&m) {
        std::fs::remove_file(&p).or_else(|_| std::fs::remove_dir(&p))?;
        return Ok(Value::Null);
    }
    if m.is_dir() {
        refuse_protected_dir(&p)?;
        if recursive {
            remove_dir_all_safe(&p)?;
        } else {
            if std::fs::read_dir(&p)?.next().is_some() {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "fs.dirNotEmpty",
                    "Directory is not empty; delete its contents first",
                )
                .into());
            }
            std::fs::remove_dir(&p)?;
        }
    } else {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                clear_readonly(&p, &m);
                std::fs::remove_file(&p)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Value::Null)
}

/// Browsable roots: existing drive letters on Windows, just / elsewhere
pub fn roots() -> Value {
    #[cfg(windows)]
    {
        let drives: Vec<String> = (b'A'..=b'Z')
            .map(|c| format!("{}:\\", c as char))
            .filter(|d| std::path::Path::new(d).exists())
            .collect();
        json!(drives)
    }
    #[cfg(not(windows))]
    json!(["/"])
}

/// Windows canonicalize adds a `\\?\` prefix; strip it for display
pub(crate) fn strip_verbatim(s: &str) -> String {
    match s.strip_prefix(r"\\?\") {
        // Only strip the prefix from drive-letter paths; \\?\UNC\server\share becomes \\server\share again
        Some(r) if r.as_bytes().get(1) == Some(&b':') => r.to_string(),
        Some(r) if r.starts_with(r"UNC\") => format!(r"\\{}", &r[4..]),
        _ => s.to_string(),
    }
}

struct FileCacheEntry {
    key: String,
    fetched: std::time::Instant,
    files: std::sync::Arc<Vec<String>>,
}

struct FileInFlight {
    done: std::sync::Mutex<Option<std::sync::Arc<Vec<String>>>>,
    cv: std::sync::Condvar,
}

struct InFlightGuard {
    key: String,
    slot: std::sync::Arc<FileInFlight>,
    completed: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            if let Some(map) = FILE_INFLIGHT.lock().unwrap().as_mut() {
                if map.get(&self.key).is_some_and(|s| std::sync::Arc::ptr_eq(s, &self.slot)) {
                    map.remove(&self.key);
                }
            }
            self.slot.cv.notify_all();
        }
    }
}

/// Bounded 8-entry LRU cache of file lists under directories
static FILE_CACHE: std::sync::Mutex<Vec<FileCacheEntry>> = std::sync::Mutex::new(Vec::new());
static FILE_INFLIGHT: std::sync::Mutex<Option<std::collections::HashMap<String, std::sync::Arc<FileInFlight>>>> =
    std::sync::Mutex::new(None);

const FILE_CACHE_CAP: usize = 8;
const FILE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(20);
const SKIP_DIRS: [&str; 9] = [".git", "node_modules", "target", "dist", "build", ".venv", "__pycache__", ".next", ".gradle"];
const MAX_FILES: usize = 50_000;

fn cached_file_list(key: &str) -> Option<std::sync::Arc<Vec<String>>> {
    let mut cache = FILE_CACHE.lock().unwrap();
    let idx = cache.iter().position(|e| e.key == key)?;
    if cache[idx].fetched.elapsed() >= FILE_CACHE_TTL {
        cache.remove(idx);
        return None;
    }
    let entry = cache.remove(idx);
    let files = entry.files.clone();
    cache.push(entry);
    Some(files)
}

/// List files under root (relative paths, /-separated). git repos use git ls-files (respecting .gitignore); otherwise walk the tree ourselves
pub(crate) fn file_list(root: &std::path::Path) -> std::sync::Arc<Vec<String>> {
    let key = root.display().to_string();
    loop {
        if let Some(hit) = cached_file_list(&key) {
            return hit;
        }
        let (slot, is_leader) = {
            let mut inflight = FILE_INFLIGHT.lock().unwrap();
            let map = inflight.get_or_insert_with(std::collections::HashMap::new);
            if let Some(existing) = map.get(&key) {
                (existing.clone(), false)
            } else {
                let s = std::sync::Arc::new(FileInFlight {
                    done: std::sync::Mutex::new(None),
                    cv: std::sync::Condvar::new(),
                });
                map.insert(key.clone(), s.clone());
                (s, true)
            }
        };
        if !is_leader {
            let mut guard = slot.done.lock().unwrap();
            while guard.is_none() {
                // Stop waiting if leader cleaned up without storing a result (e.g. panic)
                let still_running = FILE_INFLIGHT
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|m| m.get(&key))
                    .is_some_and(|s| std::sync::Arc::ptr_eq(s, &slot));
                if !still_running {
                    break;
                }
                guard = slot.cv.wait(guard).unwrap();
            }
            if let Some(files) = guard.as_ref() {
                return files.clone();
            }
            continue;
        }

        let mut cleanup = InFlightGuard {
            key: key.clone(),
            slot: slot.clone(),
            completed: false,
        };
        let list = std::sync::Arc::new(git_files(root).unwrap_or_else(|| walk_files(root)));
        {
            let mut cache = FILE_CACHE.lock().unwrap();
            if let Some(idx) = cache.iter().position(|e| e.key == key) {
                cache.remove(idx);
            } else if cache.len() >= FILE_CACHE_CAP {
                cache.remove(0);
            }
            cache.push(FileCacheEntry {
                key: key.clone(),
                fetched: std::time::Instant::now(),
                files: list.clone(),
            });
        }
        {
            let mut done = slot.done.lock().unwrap();
            *done = Some(list.clone());
        }
        if let Some(map) = FILE_INFLIGHT.lock().unwrap().as_mut() {
            if map.get(&key).is_some_and(|s| std::sync::Arc::ptr_eq(s, &slot)) {
                map.remove(&key);
            }
        }
        cleanup.completed = true;
        slot.cv.notify_all();
        return list;
    }
}

#[cfg(test)]
pub(crate) fn invalidate_file_list_cache(root: &std::path::Path) {
    let key = root.display().to_string();
    FILE_CACHE.lock().unwrap().retain(|e| e.key != key);
}

fn git_files(root: &std::path::Path) -> Option<Vec<String>> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["ls-files", "-co", "--exclude-standard", "-z"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(root);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.stderr(std::process::Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .take(MAX_FILES)
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect(),
    )
}

fn walk_files(root: &std::path::Path) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < 12 && !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    stack.push((e.path(), depth + 1));
                }
            } else if let Ok(rel) = e.path().strip_prefix(root) {
                #[cfg(windows)]
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                #[cfg(not(windows))]
                let rel_str = rel.to_string_lossy().into_owned();
                out.push(rel_str);
                if out.len() >= MAX_FILES {
                    return out;
                }
            }
        }
    }
    out
}

/// Fuzzy match score: file name contains > path contains > characters in order; shorter ranks higher. None on no match
fn score(path: &str, q: &str) -> Option<i64> {
    let p = path.to_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    let len = p.chars().count() as i64;
    if name.starts_with(q) {
        return Some(4000 - len);
    }
    if name.contains(q) {
        return Some(3000 - len);
    }
    if p.contains(q) {
        return Some(2000 - len);
    }
    let mut it = p.chars();
    for c in q.chars().filter(|c| !c.is_whitespace()) {
        it.find(|&x| x == c)?;
    }
    Some(1000 - len)
}

/// Fast shallow walk (depth <= 2) for dotfiles and gitignored root/config files not returned by `git ls-files`.
fn shallow_ignored_files(root: &std::path::Path, existing: &std::collections::HashSet<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < 2 && !SKIP_DIRS.contains(&name.as_str()) && name != ".git" {
                    stack.push((e.path(), depth + 1));
                }
            } else if ft.is_file() {
                if let Ok(rel) = e.path().strip_prefix(root) {
                    #[cfg(windows)]
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    #[cfg(not(windows))]
                    let rel_str = rel.to_string_lossy().into_owned();
                    if !existing.contains(rel_str.as_str()) {
                        out.push(rel_str);
                        if out.len() >= 1000 {
                            return out;
                        }
                    }
                }
            }
        }
    }
    out
}

/// @ files in the input box: fuzzy-find files and directories by name under root
pub fn search(root: &str, query: &str, limit: usize) -> Result<Value> {
    let dir = crate::paths::expand(root);
    if !dir.is_dir() {
        return Err(dir_not_found(&dir));
    }
    let files = file_list(&dir);
    let q = query.trim().to_lowercase().replace('\\', "/");
    // Directories are derived from the file paths
    let mut dirs: std::collections::BTreeSet<&str> = Default::default();
    for f in files.iter() {
        let mut p = f.as_str();
        while let Some((parent, _)) = p.rsplit_once('/') {
            if !dirs.insert(parent) {
                break;
            }
            p = parent;
        }
    }
    let mut hits: Vec<(i64, String, bool, bool)> = vec![];
    if q.is_empty() {
        // With no input, return top-level directories and files
        hits.extend(dirs.iter().filter(|d| !d.contains('/')).map(|d| (0, (*d).to_string(), true, false)));
        hits.extend(files.iter().filter(|f| !f.contains('/')).map(|f| (0, f.clone(), false, false)));
    } else {
        hits.extend(dirs.iter().filter_map(|d| score(d, &q).map(|s| (s + 50, (*d).to_string(), true, false))));
        hits.extend(files.iter().filter_map(|f| score(f, &q).map(|s| (s, f.clone(), false, false))));
        // Second pass: include shallow gitignored files (e.g. `.env.local`, `.yi/worktree.yaml`) ranked below tracked files
        if hits.len() < limit {
            let existing: std::collections::HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
            for extra in shallow_ignored_files(&dir, &existing) {
                if let Some(s) = score(&extra, &q) {
                    hits.push((s - 2500, extra, false, true));
                }
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    let list: Vec<Value> = hits
        .into_iter()
        .take(limit)
        .map(|(_, p, d, ignored)| {
            if ignored {
                json!({ "path": p, "isDir": d, "ignored": true })
            } else {
                json!({ "path": p, "isDir": d })
            }
        })
        .collect();
    Ok(json!(list))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_images() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nxxxx"), Some("image/png"));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image("\u{feff}  <?xml version=\"1.0\"?>\n<svg xmlns=…>".as_bytes()), Some("image/svg+xml"));
        assert_eq!(sniff_image(b"-----BEGIN OPENSSH PRIVATE KEY-----"), None);
        assert_eq!(sniff_image(b"<?xml version=\"1.0\"?><project/>"), None);
        assert_eq!(sniff_image(b""), None);
    }

    #[test]
    fn strict_image_read() {
        let dir = std::env::temp_dir().join(format!("ah-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n0123").unwrap();
        let key = dir.join("id_rsa");
        std::fs::write(&key, b"-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
        let r = read_image(png.to_str().unwrap(), true, true).unwrap();
        assert_eq!(r["mimeType"], "image/png");
        assert_eq!(r["size"], 12);
        assert!(r.get("base64").is_none());
        let r = read_image(png.to_str().unwrap(), true, false).unwrap();
        assert!(r["base64"].as_str().unwrap().len() > 0);
        assert!(read_image(key.to_str().unwrap(), true, false).is_err());
        assert!(read_image(key.to_str().unwrap(), true, true).is_err());
        // The file panel's original calls aren't checked
        assert!(read_image(key.to_str().unwrap(), false, false).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fuzzy_score() {
        assert!(score("src/hub.rs", "hub").unwrap() > score("src/github/x.rs", "hub").unwrap());
        assert!(score("app/src/store.ts", "ass").is_some());
        assert!(score("app/src/store.ts", "zz").is_none());
    }

    #[test]
    fn write_rejects_changed_file() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.txt");
        let p = f.to_str().unwrap();
        let r = write(p, "abc", None, None, false).unwrap();
        let (t, n) = (r["modified"].as_i64().unwrap(), r["size"].as_u64().unwrap());
        // Same mtime but a different size (changed within the same millisecond, or the change preserved mtime) must be stopped too
        std::fs::write(&f, "abcdef").unwrap();
        let mtime_now = mtime(&std::fs::metadata(&f).unwrap());
        assert!(write(p, "x", Some(mtime_now), Some(n), false).is_err());
        assert!(write(p, "x", Some(t - 1), Some(6), false).is_err());
        write(p, "x", Some(mtime_now), Some(6), false).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "x");
    }

    #[test]
    fn grep_finds_lines() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "hello World\nfoo bar\nworldwide\n").unwrap();
        std::fs::write(d.path().join("b.bin"), b"world\0\0").unwrap();
        let root = d.path().display().to_string();
        let o = |cs, ww, regex| GrepOpts { case_sensitive: cs, whole_word: ww, regex, ..Default::default() };
        let r = grep(&root, "world", &o(false, false, false), 10).unwrap();
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["line"], 1);
        assert_eq!(hits[0]["col"], 6);
        let r = grep(&root, "world", &o(false, true, false), 10).unwrap();
        assert_eq!(r["hits"].as_array().unwrap().len(), 1);
        let r = grep(&root, "World", &o(true, false, false), 10).unwrap();
        assert_eq!(r["hits"].as_array().unwrap().len(), 1);
        // Literal mode escapes regex syntax; regex mode reports the matched length
        assert_eq!(grep(&root, "o.b", &o(false, false, false), 10).unwrap()["hits"].as_array().unwrap().len(), 0);
        let r = grep(&root, "o+ b", &o(false, false, true), 10).unwrap();
        assert_eq!(r["hits"][0]["col"], 1);
        assert_eq!(r["hits"][0]["len"], 4);
        assert!(grep(&root, "(", &o(false, false, true), 10).is_err());
    }

    #[test]
    fn grep_lists_every_match_and_whole_words() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "a a xa a_ a\n").unwrap();
        let root = d.path().display().to_string();
        let o = GrepOpts { whole_word: true, ..Default::default() };
        let r = grep(&root, "a", &o, 10).unwrap();
        let cols: Vec<u64> = r["hits"][0]["matches"].as_array().unwrap().iter().map(|m| m[0].as_u64().unwrap()).collect();
        assert_eq!(cols, [0, 2, 10]);
        assert!(r["stat"]["a.txt"][1].as_u64() == Some(12));
    }

    #[test]
    fn replace_patterns_and_case() {
        let c = regex::Regex::new(r"(\w+)-(\w+)").unwrap().captures("foo-bar").unwrap();
        assert_eq!(expand(&parse_replace(r"$2_$1 $& $$ $9 \U$1\E!\n"), &c), "bar_foo foo-bar $ $9 FOO!\n");
        assert_eq!(expand(&parse_replace(r"\u$1"), &c), "Foo");
        assert_eq!(preserve_case("FOO", "bar"), "BAR");
        assert_eq!(preserve_case("foo", "Bar"), "bar");
        assert_eq!(preserve_case("Foo", "bar"), "Bar");
        assert_eq!(preserve_case("Foo-Bar", "baz-qux"), "Baz-Qux");
        assert_eq!(preserve_case("fOO", "bar"), "bar");
    }

    #[test]
    fn replace_keeps_bytes_and_checks_stat() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.txt");
        std::fs::write(&f, "\u{feff}foo x\r\nfoo foo\r\nend").unwrap();
        let root = d.path().display().to_string();
        let o = GrepOpts { replace: Some("bar".into()), ..Default::default() };
        let r = grep(&root, "foo", &o, 100).unwrap();
        assert_eq!(r["hits"][1]["matches"][1], json!([4, 3, "foo", "bar"]));
        let st = (r["stat"]["a.txt"][0].as_i64().unwrap(), r["stat"]["a.txt"][1].as_u64().unwrap());
        // Only the listed matches (line 2, column 4 and line 1, column 1 after the BOM)
        let file = |only: Option<Vec<(usize, usize)>>, stat| ReplaceFile { path: "a.txt".into(), stat, only, content: None };
        let out = replace(&root, "foo", &o, &[file(Some(vec![(2, 4), (1, 1)]), Some(st))], false).unwrap();
        assert_eq!(out["files"][0]["count"], 2);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "\u{feff}bar x\r\nfoo bar\r\nend");
        // A stat that doesn't match the file on disk: skipped, file untouched
        let out = replace(&root, "foo", &o, &[file(None, Some((st.0, st.1 + 1)))], false).unwrap();
        assert_eq!(out["skipped"][0]["reason"], "File was modified after search");
        assert_eq!(out["skipped"][0]["reasonDetail"]["key"], "fs.modifiedAfterSearch");
        // Dry run on a draft
        let draft = ReplaceFile { path: "a.txt".into(), stat: None, only: None, content: Some("foo\n".into()) };
        let out = replace(&root, "foo", &o, &[draft], true).unwrap();
        assert_eq!(out["files"][0]["after"], "bar\n");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "\u{feff}bar x\r\nfoo bar\r\nend");
        // Regex groups
        let o = GrepOpts { regex: true, replace: Some("<$1>".into()), ..Default::default() };
        replace(&root, r"(o+)", &o, &[file(None, None)], false).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "\u{feff}bar x\r\nf<oo> bar\r\nend");
    }

    #[test]
    fn read_flags_non_utf8() {
        let d = tempfile::tempdir().unwrap();
        let (gbk, utf) = (d.path().join("gbk.txt"), d.path().join("utf.txt"));
        std::fs::write(&gbk, b"\xc4\xe3\xba\xc3\n").unwrap(); // GBK-encoded CJK bytes
        std::fs::write(&utf, "你好\r\n").unwrap();
        assert_eq!(read(&gbk.display().to_string(), false).unwrap()["notUtf8"], true);
        let r = read(&utf.display().to_string(), false).unwrap();
        assert_eq!(r["notUtf8"], false);
        assert_eq!(r["content"], "你好\r\n");
    }

    #[test]
    fn rename_refuses_existing_but_allows_case_change() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.txt"), d.path().join("b.txt"));
        std::fs::write(&a, "1").unwrap();
        std::fs::write(&b, "2").unwrap();
        assert!(rename(&a.display().to_string(), &b.display().to_string()).is_err());
        let up = d.path().join("A.txt");
        rename(&a.display().to_string(), &up.display().to_string()).unwrap();
        let names: Vec<String> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        assert!(names.contains(&"A.txt".to_string()), "{names:?}");
    }

    #[test]
    fn grep_include_exclude() {
        let d = tempfile::tempdir().unwrap();
        for f in ["src/a.ts", "src/deep/b.ts", "lib/c.ts", "src/d.rs", "docs/src/e.ts"] {
            let p = d.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "needle\n").unwrap();
        }
        let root = d.path().display().to_string();
        let files = |inc: &str, exc: &str| {
            let o = GrepOpts { include: inc.into(), exclude: exc.into(), ..Default::default() };
            let r = grep(&root, "needle", &o, 100).unwrap();
            let mut v: Vec<String> = r["hits"].as_array().unwrap().iter().map(|h| h["path"].as_str().unwrap().to_string()).collect();
            v.sort();
            v
        };
        assert_eq!(files("*.rs", ""), ["src/d.rs"]);
        assert_eq!(files("src", ""), ["docs/src/e.ts", "src/a.ts", "src/d.rs", "src/deep/b.ts"]);
        assert_eq!(files("./src", "**/deep"), ["src/a.ts", "src/d.rs"]);
        assert_eq!(files("src/*.{ts,rs}", ""), ["docs/src/e.ts", "src/a.ts", "src/d.rs"]);
        assert_eq!(files("", "src, lib"), Vec::<String>::new());
        assert_eq!(files("", "*.ts"), ["src/d.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn read_raw_stays_inside_root() {
        let d = tempfile::tempdir().unwrap();
        let (site, secret) = (d.path().join("site"), d.path().join("secret.txt"));
        std::fs::create_dir_all(site.join("css")).unwrap();
        std::fs::write(&secret, "key").unwrap();
        std::fs::write(site.join("css/a.css"), "body{}").unwrap();
        std::os::unix::fs::symlink(&secret, site.join("x.txt")).unwrap();
        std::os::unix::fs::symlink(d.path(), site.join("up")).unwrap();
        std::os::unix::fs::symlink(site.join("css/a.css"), site.join("b.css")).unwrap();
        let root = site.to_str().unwrap();
        let rd = |rel: &str| read_raw(site.join(rel).to_str().unwrap(), Some(root));
        assert!(rd("css/a.css").is_ok());
        // Links pointing inside the directory are fine
        assert!(rd("b.css").is_ok());
        // Files pointing outside, or paths through directories pointing outside, are refused
        assert!(rd("x.txt").is_err());
        assert!(rd("up/secret.txt").is_err());
        assert!(read_raw(secret.to_str().unwrap(), Some(root)).is_err());
        // The root itself being a link works as usual
        let link_root = d.path().join("site-link");
        std::os::unix::fs::symlink(&site, &link_root).unwrap();
        let p = link_root.join("css/a.css");
        assert!(read_raw(p.to_str().unwrap(), Some(link_root.to_str().unwrap())).is_ok());
    }

    #[test]
    fn upload_and_read_raw() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub/x.bin").display().to_string();
        upload(&p, "AAEC", false).unwrap();
        assert!(upload(&p, "AAEC", false).is_err());
        assert_eq!(read_raw(&p, None).unwrap()["base64"], "AAEC");
    }

    #[test]
    fn search_walk() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src/a")).unwrap();
        std::fs::create_dir_all(d.path().join("node_modules/x")).unwrap();
        std::fs::write(d.path().join("src/a/main.rs"), "").unwrap();
        std::fs::write(d.path().join("node_modules/x/main.js"), "").unwrap();
        let r = search(&d.path().display().to_string(), "main", 10).unwrap();
        let paths: Vec<&str> = r.as_array().unwrap().iter().map(|v| v["path"].as_str().unwrap()).collect();
        assert_eq!(paths, vec!["src/a/main.rs"]);
    }

    #[test]
    fn delete_file_and_dirs() {
        let d = tempfile::tempdir().unwrap();
        let f1 = d.path().join("f1.txt");
        let f2 = d.path().join("f2.txt");
        std::fs::write(&f1, "1").unwrap();
        std::fs::write(&f2, "2").unwrap();
        delete(&f1.display().to_string(), false).unwrap();
        delete(&f2.display().to_string(), true).unwrap();
        assert!(!f1.exists() && !f2.exists());

        let empty = d.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        delete(&empty.display().to_string(), false).unwrap();
        assert!(!empty.exists());

        let nested = d.path().join("nested/sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("a.txt"), "a").unwrap();
        let err = delete(&d.path().join("nested").display().to_string(), false).unwrap_err();
        assert!(err.to_string().contains("not empty"), "{err}");
        assert!(nested.join("a.txt").exists());

        delete(&d.path().join("nested").display().to_string(), true).unwrap();
        assert!(!d.path().join("nested").exists());

        #[cfg(unix)]
        assert!(delete("/", true).is_err());
        #[cfg(windows)]
        assert!(delete(r"C:\", true).is_err());

        #[cfg(unix)]
        {
            let target = d.path().join("real-target");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("keep.txt"), "keep").unwrap();
            let link = d.path().join("link-dir");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            delete(&link.display().to_string(), true).unwrap();
            assert!(std::fs::symlink_metadata(&link).is_err());
            assert!(target.join("keep.txt").exists());
        }
    }

    #[test]
    fn list_sorts_dirs_first_and_follows_symlink() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("z_dir")).unwrap();
        std::fs::write(d.path().join("a_file.txt"), "hi").unwrap();
        std::fs::write(d.path().join("B_file.txt"), "hello").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(d.path().join("z_dir"), d.path().join("a_link_dir")).unwrap();
        let res = list(&d.path().display().to_string(), false).unwrap();
        let entries = res["entries"].as_array().unwrap();
        let names: Vec<(&str, bool)> = entries
            .iter()
            .map(|e| (e["name"].as_str().unwrap(), e["isDir"].as_bool().unwrap()))
            .collect();
        #[cfg(unix)]
        assert_eq!(
            names,
            vec![("a_link_dir", true), ("z_dir", true), ("a_file.txt", false), ("B_file.txt", false)]
        );
        #[cfg(not(unix))]
        assert_eq!(names, vec![("z_dir", true), ("a_file.txt", false), ("B_file.txt", false)]);
    }

    #[test]
    fn grep_fast_path_and_replace() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("one.txt"), "alpha beta\nfoo bar foo\n").unwrap();
        std::fs::write(d.path().join("two.txt"), "unrelated text\n").unwrap();
        let root = d.path().display().to_string();
        let o = GrepOpts { whole_word: true, ..Default::default() };
        let res = grep(&root, "foo", &o, 50).unwrap();
        let hits = res["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], "one.txt");
        assert_eq!(hits[0]["matches"].as_array().unwrap().len(), 2);

        let ro = GrepOpts { regex: true, replace: Some("$1_X".into()), ..Default::default() };
        let rres = grep(&root, "(foo)", &ro, 50).unwrap();
        let m = rres["hits"][0]["matches"].as_array().unwrap();
        assert_eq!(m[0][3], "foo_X");
    }

    #[test]
    fn grep_regex_line_anchors_lf_and_crlf() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("lf.txt"), "before\nfoo\nxfoo\nfoox\nafter\n").unwrap();
        std::fs::write(d.path().join("crlf.txt"), "one\r\nfoo\r\nfoo \r\ntwo\r\n").unwrap();
        let root = d.path().display().to_string();
        let o = GrepOpts { regex: true, ..Default::default() };
        let res = grep(&root, "^foo$", &o, 50).unwrap();
        let hits = res["hits"].as_array().unwrap();
        let mut got: Vec<(&str, u64)> = hits
            .iter()
            .map(|h| (h["path"].as_str().unwrap(), h["line"].as_u64().unwrap()))
            .collect();
        got.sort();
        assert_eq!(got, vec![("crlf.txt", 2), ("lf.txt", 2)]);
    }

    #[test]
    fn read_if_changed_short_circuits_on_matching_stat() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("doc.txt");
        let ps = p.display().to_string();
        std::fs::write(&p, "hello\n").unwrap();
        let first = read_if_changed(&ps, false, None).unwrap();
        assert_eq!(first["content"], "hello\n");
        let modified = first["modified"].as_i64().unwrap();
        let size = first["size"].as_u64().unwrap();

        let same = read_if_changed(&ps, false, Some((modified, size))).unwrap();
        assert_eq!(same["unchanged"], true);
        assert!(same.get("content").is_none());

        std::fs::write(&p, "hello world!\n").unwrap();
        let changed = read_if_changed(&ps, false, Some((modified, size))).unwrap();
        assert!(changed.get("unchanged").is_none());
        assert_eq!(changed["content"], "hello world!\n");
    }

    #[test]
    fn read_flags_trailing_incomplete_utf8_when_not_truncated() {
        let d = tempfile::tempdir().unwrap();
        let latin = d.path().join("latin1.txt");
        std::fs::write(&latin, b"caf\xe9").unwrap();
        let r = read(&latin.display().to_string(), false).unwrap();
        assert_eq!(r["truncated"], false);
        assert_eq!(r["binary"], false);
        assert_eq!(r["notUtf8"], true);

        let cut_seq = d.path().join("cut.txt");
        std::fs::write(&cut_seq, b"hello\xe4\xb8").unwrap();
        let r2 = read(&cut_seq.display().to_string(), false).unwrap();
        assert_eq!(r2["truncated"], false);
        assert_eq!(r2["notUtf8"], true);

        // Large valid UTF-8 file where MAX_READ lands mid-character: truncated=true, notUtf8=false
        let big_valid = d.path().join("big-utf8.txt");
        let mut bytes = vec![b'a'; (MAX_READ as usize) - 1];
        bytes.extend_from_slice("中".as_bytes());
        bytes.extend_from_slice(b"tail");
        std::fs::write(&big_valid, &bytes).unwrap();
        let r3 = read(&big_valid.display().to_string(), false).unwrap();
        assert_eq!(r3["truncated"], true);
        assert_eq!(r3["notUtf8"], false);

        // Large file ending in invalid trailing UTF-8 read with tail=true: truncated=true, notUtf8=true
        let big_bad_tail = d.path().join("big-bad-tail.txt");
        let mut tail_bytes = vec![b'a'; (MAX_READ as usize) + 16];
        tail_bytes.extend_from_slice(b"\xe9");
        std::fs::write(&big_bad_tail, &tail_bytes).unwrap();
        let r4 = read(&big_bad_tail.display().to_string(), true).unwrap();
        assert_eq!(r4["truncated"], true);
        assert_eq!(r4["notUtf8"], true);
    }

    #[test]
    fn write_create_only_and_deleted_conflict_checks() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("item.txt");
        let p = f.to_str().unwrap();

        let created = write(p, "v1", None, None, true).unwrap();
        let m1 = created["modified"].as_i64().unwrap();
        let s1 = created["size"].as_u64().unwrap();
        assert!(write(p, "v2", None, None, true).is_err());

        // External deletion must reject expected conflict write, but allow unconditional overwrite
        std::fs::remove_file(&f).unwrap();
        let err = write(p, "resurrect", Some(m1), Some(s1), false).unwrap_err();
        assert!(err.to_string().contains("modified on disk"), "{err}");
        assert!(!f.exists());

        write(p, "overwrite", None, None, false).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "overwrite");

        #[cfg(unix)]
        {
            let target = d.path().join("missing-target.txt");
            let link = d.path().join("dangling.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(write(link.to_str().unwrap(), "x", None, None, true).is_err());
            assert!(!target.exists());
        }
    }

    #[test]
    fn grep_long_line_respects_limit_and_overrides_support_single_match_replace() {
        let d = tempfile::tempdir().unwrap();
        let long_line = "a ".repeat(50_000);
        std::fs::write(d.path().join("min.js"), &long_line).unwrap();
        std::fs::write(d.path().join("draft.txt"), "disk line\n").unwrap();
        let root = d.path().display().to_string();

        let started = std::time::Instant::now();
        let r = grep(&root, "a", &GrepOpts::default(), 25).unwrap();
        assert!(started.elapsed().as_secs() < 2);
        assert_eq!(r["truncated"], true);
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["matches"].as_array().unwrap().len(), 25);

        let mut overrides = HashMap::new();
        overrides.insert("draft.txt".to_string(), "alpha foo\nbeta foo\ngamma foo\n".to_string());
        let o = GrepOpts { replace: Some("BAR".into()), overrides, ..Default::default() };
        let gr = grep(&root, "foo", &o, 50).unwrap();
        let draft_hits = gr["hits"].as_array().unwrap();
        assert_eq!(draft_hits.len(), 3);
        assert!(gr["stat"].get("draft.txt").is_none());

        let draft = ReplaceFile {
            path: "draft.txt".into(),
            stat: None,
            only: Some(vec![(2, 5)]),
            content: Some("alpha foo\nbeta foo\ngamma foo\n".into()),
        };
        let out = replace(&root, "foo", &GrepOpts { replace: Some("BAR".into()), ..Default::default() }, &[draft], true).unwrap();
        assert_eq!(out["files"][0]["count"], 1);
        assert_eq!(out["files"][0]["after"], "alpha foo\nbeta BAR\ngamma foo\n");

        // Stale coordinate against draft must skip rather than mis-replace
        let stale = ReplaceFile {
            path: "draft.txt".into(),
            stat: None,
            only: Some(vec![(2, 99)]),
            content: Some("alpha foo\nbeta foo\ngamma foo\n".into()),
        };
        let stale_out = replace(&root, "foo", &GrepOpts { replace: Some("BAR".into()), ..Default::default() }, &[stale], true).unwrap();
        assert_eq!(stale_out["files"].as_array().unwrap().len(), 0);
        assert_eq!(stale_out["skipped"][0]["reason"], "File was modified after search");
        assert_eq!(stale_out["skipped"][0]["reasonDetail"]["key"], "fs.modifiedAfterSearch");
    }

    #[test]
    fn replace_rejects_traversal_absolute_and_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "secret foo\n").unwrap();
        let root = workspace.display().to_string();

        let opts = GrepOpts { replace: Some("BAR".into()), ..Default::default() };
        let trav = ReplaceFile { path: "../outside.txt".into(), stat: None, only: None, content: None };
        let abs = ReplaceFile { path: outside.display().to_string(), stat: None, only: None, content: None };
        let res = replace(&root, "foo", &opts, &[trav, abs], false).unwrap();
        assert_eq!(res["files"].as_array().unwrap().len(), 0);
        assert_eq!(res["skipped"].as_array().unwrap().len(), 2);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret foo\n");

        // Valid in-workspace replace returns a non-verbatim `abs` path (no Windows `\\?\` prefix)
        let inside = workspace.join("ok.txt");
        std::fs::write(&inside, "hello foo\n").unwrap();
        let ok_file = ReplaceFile { path: "ok.txt".into(), stat: None, only: None, content: None };
        let res_ok = replace(&root, "foo", &opts, &[ok_file], false).unwrap();
        assert_eq!(res_ok["files"].as_array().unwrap().len(), 1);
        let returned_abs = res_ok["files"][0]["abs"].as_str().unwrap();
        assert!(
            !returned_abs.starts_with(r"\\?\"),
            "replace() must strip Windows verbatim prefix from abs: {returned_abs}"
        );

        #[cfg(unix)]
        {
            let link = workspace.join("escape.txt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let sym = ReplaceFile { path: "escape.txt".into(), stat: None, only: None, content: None };
            let res_sym = replace(&root, "foo", &opts, &[sym], false).unwrap();
            assert_eq!(res_sym["files"].as_array().unwrap().len(), 0);
            assert_eq!(res_sym["skipped"].as_array().unwrap().len(), 1);
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret foo\n");
        }
    }

    #[test]
    fn read_media_validates_magic_bytes_and_reads_ranges() {
        use base64::Engine;
        let tmp = tempfile::tempdir().unwrap();
        let mp4 = tmp.path().join("demo.mp4");
        let mut payload = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41".to_vec();
        payload.extend_from_slice(b"VIDEO_BODY_0123456789");
        std::fs::write(&mp4, &payload).unwrap();

        let secret = tmp.path().join("fake.mp4");
        std::fs::write(&secret, b"-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();

        let mp4_path = mp4.display().to_string();
        let secret_path = secret.display().to_string();

        // Strict magic-byte check rejects secret masquerading as .mp4
        assert!(read_media(&secret_path, "video", true, true, None, None).is_err());
        assert!(read_media(&secret_path, "html", true, true, None, None).is_err());

        // Probe reports rangeSupported + size + mimeType
        let probed = read_media(&mp4_path, "video", true, true, None, None).unwrap();
        assert_eq!(probed["rangeSupported"], true);
        assert_eq!(probed["size"], payload.len() as u64);
        assert_eq!(probed["mimeType"], "video/mp4");

        // Exact bounded 2-byte Range probe (Safari/AVFoundation style)
        let first2 = read_media(&mp4_path, "video", true, false, Some(0), Some(2)).unwrap();
        let b2 = base64::engine::general_purpose::STANDARD
            .decode(first2["base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(b2, &payload[..2]);

        // Mid-file slice
        let mid = read_media(&mp4_path, "video", true, false, Some(24), Some(10)).unwrap();
        let bmid = base64::engine::general_purpose::STANDARD
            .decode(mid["base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(bmid, b"VIDEO_BODY");

        // read_raw_range enforces root containment
        let root_dir = tmp.path().join("root");
        std::fs::create_dir_all(&root_dir).unwrap();
        let inside = root_dir.join("clip.bin");
        std::fs::write(&inside, b"0123456789abcdef").unwrap();
        let slice = read_raw_range(&inside.display().to_string(), Some(&root_dir.display().to_string()), 4, 6).unwrap();
        let dec = base64::engine::general_purpose::STANDARD
            .decode(slice["base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(dec, b"456789");
        assert!(read_raw_range(&mp4_path, Some(&root_dir.display().to_string()), 0, 4).is_err());
    }

    #[test]
    fn notebook_read_detaches_large_outputs_and_preserves_max_read() {
        assert_eq!(MAX_READ, 1024 * 1024);

        let tmp = tempfile::tempdir().unwrap();
        let non_nb = tmp.path().join("notes.json");
        std::fs::write(&non_nb, "{}").unwrap();
        let ext_err = read_notebook(&non_nb.display().to_string(), None).unwrap_err();
        let ext_app = ext_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(ext_app.code, error_codes::INVALID_PARAMS);
        assert_eq!(ext_app.key(), Some("fs.invalidNotebookPath"));

        let big_png = "A".repeat(400);
        let big_svg = format!("<svg>{}</svg>", "B".repeat(400));
        let big_stream = "line\n".repeat(100);
        let big_tb = vec!["frame".repeat(80), "boom".repeat(40)];
        let nb = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [
                {
                    "cell_type": "code",
                    "id": "cell-0",
                    "source": ["print('hi')"],
                    "metadata": {},
                    "outputs": [
                        {
                            "output_type": "display_data",
                            "data": {
                                "text/plain": "small",
                                "image/png": big_png,
                                "image/svg+xml": big_svg
                            },
                            "metadata": {}
                        },
                        {
                            "output_type": "stream",
                            "name": "stdout",
                            "text": big_stream
                        },
                        {
                            "output_type": "error",
                            "ename": "ValueError",
                            "evalue": "bad",
                            "traceback": big_tb
                        }
                    ]
                }
            ]
        });
        let nb_path = tmp.path().join("demo.ipynb");
        std::fs::write(&nb_path, serde_json::to_string_pretty(&nb).unwrap()).unwrap();

        let res = read_notebook(&nb_path.display().to_string(), Some(200)).unwrap();
        assert_eq!(res["detachedCount"], 4);
        assert_eq!(res["truncated"], false);
        let etag = res["etag"].as_str().unwrap();
        let (_ms, hash_prefix) = etag.split_once(':').unwrap();
        assert_eq!(hash_prefix.len(), 16);

        let skinny: Value = serde_json::from_str(res["content"].as_str().unwrap()).unwrap();
        let outs = skinny["cells"][0]["outputs"].as_array().unwrap();
        assert_eq!(outs[0]["data"]["text/plain"], "small");
        let png_ref = &outs[0]["data"]["image/png"]["__yiOutputRef"];
        assert_eq!(png_ref["id"], "c0-o0-image_png");
        assert_eq!(png_ref["mime"], "image/png");
        assert_eq!(png_ref["sha256"].as_str().unwrap().len(), 64);
        assert!(png_ref["bytes"].as_u64().unwrap() > 400);

        let svg_ref = &outs[0]["data"]["image/svg+xml"]["__yiOutputRef"];
        assert_eq!(svg_ref["id"], "c0-o0-image_svg_xml");
        assert_eq!(svg_ref["mime"], "image/svg+xml");

        let stream_ref = &outs[1]["text"]["__yiOutputRef"];
        assert_eq!(stream_ref["id"], "c0-o1-stream_stdout");
        assert_eq!(stream_ref["mime"], "stream/stdout");

        let tb_ref = &outs[2]["traceback"]["__yiOutputRef"];
        assert_eq!(tb_ref["id"], "c0-o2-error_traceback");
        assert_eq!(tb_ref["mime"], "error/traceback");

        // Passing max_inline_output_bytes = Some(0) disables detachment (full raw JSON)
        let full = read_notebook(&nb_path.display().to_string(), Some(0)).unwrap();
        assert_eq!(full["detachedCount"], 0);
        assert!(!full["content"].as_str().unwrap().contains("__yiOutputRef"));

        // Already-detached __yiOutputRef values must be skipped by detach_notebook_outputs (no double-wrapping)
        let mut already_skinny = skinny.clone();
        assert_eq!(detach_notebook_outputs(&mut already_skinny, 10).unwrap(), 0);
    }

    #[test]
    fn notebook_read_output_enforces_etag_sha256_and_size_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let nb_path = tmp.path().join("fetch.ipynb");
        let big_png = "Z".repeat(512);
        let nb = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [{
                "cell_type": "code",
                "source": [],
                "metadata": {},
                "outputs": [{
                    "output_type": "display_data",
                    "data": { "image/png": big_png },
                    "metadata": {}
                }]
            }]
        });
        std::fs::write(&nb_path, serde_json::to_string(&nb).unwrap()).unwrap();
        let path_str = nb_path.display().to_string();

        let read_res = read_notebook(&path_str, Some(100)).unwrap();
        let etag = read_res["etag"].as_str().unwrap().to_string();
        let skinny: Value = serde_json::from_str(read_res["content"].as_str().unwrap()).unwrap();
        let ref_obj = &skinny["cells"][0]["outputs"][0]["data"]["image/png"]["__yiOutputRef"];
        let ref_id = ref_obj["id"].as_str().unwrap();
        let sha = ref_obj["sha256"].as_str().unwrap();

        let fetched = read_notebook_output(&path_str, ref_id, Some(&etag), Some(sha)).unwrap();
        assert_eq!(fetched["refId"], ref_id);
        assert_eq!(fetched["mime"], "image/png");
        assert_eq!(fetched["value"], big_png);
        assert_eq!(fetched["sha256"], sha);
        assert_eq!(fetched["etag"], etag);

        // Case-insensitive & trimmed expectedSha256 must succeed
        let upper_sha = format!("  {}  ", sha.to_ascii_uppercase());
        let fetched_upper = read_notebook_output(&path_str, ref_id, Some(&etag), Some(&upper_sha)).unwrap();
        assert_eq!(fetched_upper["value"], big_png);

        // Etag mismatch -> CONFLICT with fs.modifiedConflict
        let etag_err = read_notebook_output(&path_str, ref_id, Some("0:deadbeefdeadbeef"), Some(sha))
            .unwrap_err();
        let etag_app = etag_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(etag_app.code, error_codes::CONFLICT);
        assert_eq!(etag_app.key(), Some("fs.modifiedConflict"));

        // sha256 mismatch -> CONFLICT with fs.modifiedConflict
        let sha_err = read_notebook_output(&path_str, ref_id, Some(&etag), Some("0000"))
            .unwrap_err();
        let sha_app = sha_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(sha_app.code, error_codes::CONFLICT);
        assert_eq!(sha_app.key(), Some("fs.modifiedConflict"));

        // Missing refId -> NOT_FOUND with fs.notebookOutputNotFound + refId param
        let missing_err = read_notebook_output(&path_str, "c9-o9-image_png", Some(&etag), None)
            .unwrap_err();
        let missing_app = missing_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(missing_app.code, error_codes::NOT_FOUND);
        assert_eq!(missing_app.key(), Some("fs.notebookOutputNotFound"));
        assert_eq!(
            missing_app.detail.as_ref().unwrap().params["refId"],
            "c9-o9-image_png"
        );

        // Single output > 10 MiB inside a < 20 MiB notebook -> fs.notebookOutputTooLarge + limitMb=10
        let huge_path = tmp.path().join("huge-out.ipynb");
        let huge_payload = "X".repeat(MAX_SINGLE_OUTPUT_BYTES + 1024);
        let huge_nb = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [{
                "cell_type": "code",
                "source": [],
                "metadata": {},
                "outputs": [{
                    "output_type": "display_data",
                    "data": { "image/png": huge_payload },
                    "metadata": {}
                }]
            }]
        });
        std::fs::write(&huge_path, serde_json::to_string(&huge_nb).unwrap()).unwrap();
        let huge_err = read_notebook_output(
            &huge_path.display().to_string(),
            "c0-o0-image_png",
            None,
            None,
        )
        .unwrap_err();
        let huge_app = huge_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(huge_app.code, error_codes::INVALID_PARAMS);
        assert_eq!(huge_app.key(), Some("fs.notebookOutputTooLarge"));
        assert_eq!(huge_app.detail.as_ref().unwrap().params["limitMb"], 10);
    }

    #[test]
    fn notebook_write_rehydrates_reordered_and_duplicated_cells_and_rejects_missing_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let nb_path = tmp.path().join("edit.ipynb");
        let big_png = "PNGDATA_".repeat(80);
        let big_stream = "STDOUT_LINE\n".repeat(40);
        let original = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [
                {
                    "cell_type": "code",
                    "id": "orig-0",
                    "source": ["x = 1"],
                    "metadata": {},
                    "outputs": [
                        {
                            "output_type": "display_data",
                            "data": { "image/png": big_png },
                            "metadata": {}
                        },
                        {
                            "output_type": "stream",
                            "name": "stdout",
                            "text": big_stream
                        }
                    ]
                }
            ]
        });
        std::fs::write(&nb_path, serde_json::to_string_pretty(&original).unwrap()).unwrap();
        let path_str = nb_path.display().to_string();

        let read_res = read_notebook(&path_str, Some(100)).unwrap();
        let etag = read_res["etag"].as_str().unwrap().to_string();
        let mut skinny: Value = serde_json::from_str(read_res["content"].as_str().unwrap()).unwrap();

        // Reorder by inserting a Markdown cell at index 0, and duplicate the code cell at index 2
        // with a renumbered ref id (exercising both `(id, sha256)` hit and `sha256` fallback).
        let orig_cell = skinny["cells"][0].clone();
        let mut dup_cell = orig_cell.clone();
        dup_cell["id"] = json!("dup-2");
        dup_cell["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["id"] = json!("c2-o0-image_png");
        let upper_png_sha = dup_cell["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["sha256"]
            .as_str()
            .unwrap()
            .to_ascii_uppercase();
        dup_cell["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["sha256"] = json!(upper_png_sha);
        skinny["cells"] = json!([
            { "cell_type": "markdown", "id": "md-top", "source": ["# Heading"], "metadata": {} },
            orig_cell,
            dup_cell,
        ]);

        // Stale etag must fail with CONFLICT + fs.modifiedConflict
        let stale_err = write_notebook(
            &path_str,
            &serde_json::to_string(&skinny).unwrap(),
            Some("0:stale000000000000"),
        )
        .unwrap_err();
        let stale_app = stale_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(stale_app.code, error_codes::CONFLICT);
        assert_eq!(stale_app.key(), Some("fs.modifiedConflict"));

        // Save with valid etag succeeds and losslessly rehydrates both cells
        let saved = write_notebook(
            &path_str,
            &serde_json::to_string(&skinny).unwrap(),
            Some(&etag),
        )
        .unwrap();
        let new_etag = saved["etag"].as_str().unwrap().to_string();
        assert_ne!(new_etag, etag);

        let disk_raw = std::fs::read_to_string(&nb_path).unwrap();
        assert!(
            !disk_raw.contains("__yiOutputRef"),
            "saved notebook on disk must never contain __yiOutputRef placeholders"
        );
        let disk_doc: Value = serde_json::from_str(&disk_raw).unwrap();
        assert_eq!(disk_doc["cells"].as_array().unwrap().len(), 3);
        assert_eq!(disk_doc["cells"][1]["outputs"][0]["data"]["image/png"], big_png);
        assert_eq!(disk_doc["cells"][1]["outputs"][1]["text"], big_stream);
        assert_eq!(disk_doc["cells"][2]["outputs"][0]["data"]["image/png"], big_png);
        assert_eq!(disk_doc["cells"][2]["outputs"][1]["text"], big_stream);

        // Empty-id __yiOutputRef must be rejected even if sha256 matches an existing output
        let mut empty_id = skinny.clone();
        empty_id["cells"][1]["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["id"] = json!("   ");
        let empty_id_err = write_notebook(
            &path_str,
            &serde_json::to_string(&empty_id).unwrap(),
            Some(&new_etag),
        )
        .unwrap_err();
        let empty_id_app = empty_id_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(empty_id_app.code, error_codes::CONFLICT);
        assert_eq!(empty_id_app.key(), Some("fs.invalidNotebook"));
        assert_eq!(std::fs::read_to_string(&nb_path).unwrap(), disk_raw);

        // Unresolvable __yiOutputRef must fail with CONFLICT + fs.invalidNotebook and leave disk untouched
        let mut bad = skinny.clone();
        bad["cells"][1]["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["sha256"] =
            json!("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
        let missing_ref_err = write_notebook(
            &path_str,
            &serde_json::to_string(&bad).unwrap(),
            Some(&new_etag),
        )
        .unwrap_err();
        let missing_app = missing_ref_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(missing_app.code, error_codes::CONFLICT);
        assert_eq!(missing_app.key(), Some("fs.invalidNotebook"));
        assert_eq!(std::fs::read_to_string(&nb_path).unwrap(), disk_raw);

        // Verbatim preservation when no outputs contain __yiOutputRef (and non-output metadata key is allowed)
        let custom_raw = "{\"nbformat\":4,\"cells\":[{\"cell_type\":\"markdown\",\"source\":[],\"metadata\":{\"note\":{\"__yiOutputRef\":\"literal\"}}}]}";
        let verb = write_notebook(&path_str, custom_raw, Some(&new_etag)).unwrap();
        assert_eq!(std::fs::read_to_string(&nb_path).unwrap(), custom_raw);
        assert!(verb["etag"].as_str().is_some());

        // Notebook exceeding 20 MiB fails with fs.notebookTooLarge + limitMb=20
        let oversized = " ".repeat(MAX_NOTEBOOK_READ as usize + 1);
        let size_err = write_notebook(&path_str, &oversized, None).unwrap_err();
        let size_app = size_err.downcast_ref::<AppError>().unwrap();
        assert_eq!(size_app.code, error_codes::INVALID_PARAMS);
        assert_eq!(size_app.key(), Some("fs.notebookTooLarge"));
        assert_eq!(size_app.detail.as_ref().unwrap().params["limitMb"], 20);
    }

    #[test]
    fn notebook_rehydrate_budget_reorder_sha_fallback_and_long_filename() {
        let tmp = tempfile::tempdir().unwrap();
        // ri-35: long filename (~210 bytes) must not fail atomic write with ENAMETOOLONG
        let long_name = format!("{}.ipynb", "a".repeat(200));
        let nb_path = tmp.path().join(&long_name);
        let path_str = nb_path.display().to_string();

        let big_img = "B".repeat(3 * 1024 * 1024);
        let nb = json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {},
            "cells": [
                {
                    "id": "cell-0",
                    "cell_type": "code",
                    "execution_count": 1,
                    "metadata": {},
                    "source": ["plot()\n"],
                    "outputs": [{
                        "output_type": "display_data",
                        "metadata": {},
                        "data": { "image/png": big_img }
                    }]
                }
            ]
        });
        std::fs::write(&nb_path, serde_json::to_string(&nb).unwrap()).unwrap();

        let read_res = read_notebook(&path_str, Some(64 * 1024)).unwrap();
        let etag = read_res["etag"].as_str().unwrap().to_string();
        let skinny: Value = serde_json::from_str(read_res["content"].as_str().unwrap()).unwrap();
        let ref_obj = skinny["cells"][0]["outputs"][0]["data"]["image/png"].clone();
        let ref_id = ref_obj["__yiOutputRef"]["id"].as_str().unwrap().to_string();
        let ref_sha = ref_obj["__yiOutputRef"]["sha256"].as_str().unwrap().to_string();

        // ri-1: duplicating 3 MiB ref 8 times (>20 MiB) must fail early with fs.notebookTooLarge
        let mut bomb_cells = Vec::new();
        for i in 0..8 {
            bomb_cells.push(json!({
                "id": format!("c{i}"),
                "cell_type": "code",
                "execution_count": i + 1,
                "metadata": {},
                "source": ["x\n"],
                "outputs": [{
                    "output_type": "display_data",
                    "metadata": {},
                    "data": { "image/png": ref_obj.clone() }
                }]
            }));
        }
        let bomb_err = write_notebook(
            &path_str,
            &serde_json::to_string(&json!({ "nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": bomb_cells })).unwrap(),
            Some(&etag),
        )
        .unwrap_err();
        assert_eq!(
            bomb_err.downcast_ref::<AppError>().unwrap().key(),
            Some("fs.notebookTooLarge")
        );

        // ri-9: prepend a cell so the output moves from c0 -> c1, save, then fetch using old ref_id + sha256
        let mut reordered = skinny.clone();
        reordered["cells"].as_array_mut().unwrap().insert(
            0,
            json!({ "id": "md-0", "cell_type": "markdown", "metadata": {}, "source": ["# Prepended\n"] }),
        );
        let saved = write_notebook(
            &path_str,
            &serde_json::to_string(&reordered).unwrap(),
            Some(&etag),
        )
        .unwrap();
        let new_etag = saved["etag"].as_str().unwrap().to_string();

        let fetched = read_notebook_output(
            &path_str,
            &format!("  {ref_id}  "),
            Some(&new_etag),
            Some(&ref_sha),
        )
        .expect("read_notebook_output must fall back to sha256 match after cell reorder");
        assert_eq!(fetched["sha256"], ref_sha);
        assert_eq!(fetched["value"], big_img);
    }

    #[cfg(unix)]
    #[test]
    fn notebook_symlink_safety_and_unix_permissions_preserved() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let real_nb = tmp.path().join("real.ipynb");
        let initial = "{\"nbformat\":4,\"cells\":[]}\n";
        std::fs::write(&real_nb, initial).unwrap();
        std::fs::set_permissions(&real_nb, std::fs::Permissions::from_mode(0o640)).unwrap();

        let link_nb = tmp.path().join("link.ipynb");
        std::os::unix::fs::symlink(&real_nb, &link_nb).unwrap();

        // Reading & writing through a valid .ipynb symlink preserves the symlink AND target permissions
        let r = read_notebook(&link_nb.display().to_string(), None).unwrap();
        let etag = r["etag"].as_str().unwrap();
        let updated = "{\"nbformat\":4,\"cells\":[{\"cell_type\":\"markdown\",\"source\":[\"# hi\"],\"metadata\":{}}]}\n";
        write_notebook(&link_nb.display().to_string(), updated, Some(etag)).unwrap();

        assert!(
            std::fs::symlink_metadata(&link_nb).unwrap().file_type().is_symlink(),
            "write_notebook must update the resolved target and never replace the symlink itself"
        );
        assert_eq!(std::fs::read_to_string(&real_nb).unwrap(), updated);
        assert_eq!(
            std::fs::metadata(&real_nb).unwrap().permissions().mode() & 0o777,
            0o640,
            "atomic write must preserve existing Unix file permissions"
        );

        // Symlink pointing to a non-.ipynb target must be rejected on both read and write
        let secret = tmp.path().join("secret.txt");
        std::fs::write(&secret, "{\"nbformat\":4,\"cells\":[]}\n").unwrap();
        let evil_link = tmp.path().join("evil.ipynb");
        std::os::unix::fs::symlink(&secret, &evil_link).unwrap();

        let read_evil = read_notebook(&evil_link.display().to_string(), None).unwrap_err();
        assert_eq!(
            read_evil.downcast_ref::<AppError>().unwrap().key(),
            Some("fs.invalidNotebookPath")
        );
        let write_evil = write_notebook(&evil_link.display().to_string(), updated, None).unwrap_err();
        assert_eq!(
            write_evil.downcast_ref::<AppError>().unwrap().key(),
            Some("fs.invalidNotebookPath")
        );
        assert_eq!(
            std::fs::read_to_string(&secret).unwrap(),
            "{\"nbformat\":4,\"cells\":[]}\n"
        );

        // Dangling symlink must fail cleanly with NOT_FOUND on both read and write
        let dangling = tmp.path().join("dangling.ipynb");
        std::os::unix::fs::symlink(tmp.path().join("missing.ipynb"), &dangling).unwrap();
        assert_eq!(
            read_notebook(&dangling.display().to_string(), None)
                .unwrap_err()
                .downcast_ref::<AppError>()
                .unwrap()
                .code,
            error_codes::NOT_FOUND
        );
        assert_eq!(
            write_notebook(&dangling.display().to_string(), updated, None)
                .unwrap_err()
                .downcast_ref::<AppError>()
                .unwrap()
                .code,
            error_codes::NOT_FOUND
        );
    }
}

#[cfg(test)]
mod verbatim_tests {
    #[test]
    fn strip() {
        assert_eq!(super::strip_verbatim(r"\\?\D:\git\a"), r"D:\git\a");
        assert_eq!(super::strip_verbatim(r"\\?\C:\foo&bar\a.txt"), r"C:\foo&bar\a.txt");
        assert_eq!(super::strip_verbatim(r"\\?\UNC\srv\share\x"), r"\\srv\share\x");
        assert_eq!(super::strip_verbatim("/home/a"), "/home/a");
    }

    #[test]
    fn normalize_shell_path_and_fallback_parent() {
        assert_eq!(
            super::normalize_windows_shell_path(r"\\?\C:\Users\windows\Downloads\a.zip"),
            r"C:\Users\windows\Downloads\a.zip"
        );
        assert_eq!(
            super::normalize_windows_shell_path("C:/Users/windows/Downloads/a.zip"),
            r"C:\Users\windows\Downloads\a.zip"
        );
        assert_eq!(
            super::normalize_windows_shell_path(r"\\?\UNC\srv\share\dir/a.zip"),
            r"\\srv\share\dir\a.zip"
        );

        assert_eq!(
            super::windows_reveal_fallback_parent(r"C:\Users\windows\Downloads\a.zip").as_deref(),
            Some(r"C:\Users\windows\Downloads")
        );
        assert_eq!(
            super::windows_reveal_fallback_parent(r"D:\a.zip").as_deref(),
            Some(r"D:\")
        );
        assert_eq!(super::windows_reveal_fallback_parent(r"D:\"), None);
        assert_eq!(super::windows_reveal_fallback_parent(r"D:"), None);
        assert_eq!(
            super::windows_reveal_fallback_parent(r"\\srv\share\sub\a.zip").as_deref(),
            Some(r"\\srv\share\sub")
        );
        assert_eq!(
            super::windows_reveal_fallback_parent(r"\\srv\share\a.zip").as_deref(),
            Some(r"\\srv\share")
        );
        assert_eq!(super::windows_reveal_fallback_parent(r"\\srv\share"), None);
        assert_eq!(super::windows_reveal_fallback_parent(r"\\srv\share\"), None);
    }
}
