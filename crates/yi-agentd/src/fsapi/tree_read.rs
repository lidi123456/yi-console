use super::{is_directory_err, map_not_found, mtime, strip_verbatim, MAX_RAW};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use yi_proto::{error_codes, AppError, DirEntry};

pub(super) const MAX_READ: u64 = 1024 * 1024;
/// Size limit for image previews in the file panel
const MAX_IMAGE: u64 = 10 * 1024 * 1024;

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
pub(super) fn sniff_image(h: &[u8]) -> Option<&'static str> {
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
