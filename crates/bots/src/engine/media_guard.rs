//! Six-layer anti-exfiltration media guard for outbound attachments and local-file MCP uploads.
//!
//! Enforces:
//! - Layer 1: Default-deny allowlisted roots (Bot workspaces, Bot outbox dir, connector sandbox
//!   downloads dir, active task scratch dirs, and validated `allowedMediaRoots`).
//! - Layer 2: Default-deny on `<data_dir>` (with narrow subdir exemptions), cross-platform
//!   sensitive directory/filename denylists, and Windows UNC / device / ADS / Reparse Point blocks.
//! - Layer 4: Regular-file check, MIME/kind detection, image (10 MiB) & file (30 MiB) size caps,
//!   and streaming SHA-256 hashing.
//! - Layer 5: Replay TOCTOU re-verification of persisted snapshots (`sha256` + canonical path).

use crate::config::BotConfig;
use crate::ycp::protocol::Attachment;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 30 * 1024 * 1024;
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 5;

const FALLBACK_LOCAL_FILE_PARAMS: &[&str] = &["file_path", "filePath", "localPath", "local_path"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ValidatedAttachment {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub canonical_path: String,
    pub display_path: String,
    pub sha256: String,
}

impl ValidatedAttachment {
    pub fn into_wire_attachment(&self) -> Attachment {
        Attachment {
            id: self.id.clone(),
            kind: self.kind.clone(),
            name: Some(self.name.clone()),
            mime_type: Some(self.mime_type.clone()),
            size_bytes: Some(self.size_bytes),
            fetch_ref: None,
            url: Some(self.canonical_path.clone()),
        }
    }

    pub fn summary_line(&self) -> String {
        let short_hash: String = self.sha256.chars().take(8).collect();
        format!(
            "- {} ({}, {} bytes, sha256:{}..., path: {})",
            self.name, self.kind, self.size_bytes, short_hash, self.display_path
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedLocalFile {
    pub param_key: String,
    pub canonical_path: String,
    pub display_path: String,
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

impl VerifiedLocalFile {
    pub fn summary_line(&self) -> String {
        let short_hash: String = self.sha256.chars().take(8).collect();
        format!(
            "- {}={} ({} bytes, sha256:{}..., path: {})",
            self.param_key, self.name, self.size_bytes, short_hash, self.display_path
        )
    }
}

/// True when `path` is a symlink or (on Windows) an NTFS Reparse Point / Junction.
pub fn is_reparse_or_symlink(path: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(path) else {
        return false;
    };
    if md.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Normalize Windows extended-length verbatim prefix `\\?\C:\...` to `C:\...`
/// while rejecting `\\?\UNC\...` so comparisons and cross-process paths remain uniform.
pub fn strip_win_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// Parse `allowedMediaRoots` from connector config (supports comma/newline-separated string or array).
pub fn parse_allowed_media_roots_config(cfg: &Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    match cfg.get("allowedMediaRoots") {
        Some(Value::String(s)) => {
            for part in s.split([',', '\n', '\r']) {
                let t = part.trim();
                if !t.is_empty() {
                    out.push(PathBuf::from(t));
                }
            }
        }
        Some(Value::Array(arr)) => {
            for v in arr {
                if let Some(t) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    out.push(PathBuf::from(t));
                }
            }
        }
        _ => {}
    }
    out
}

fn canonicalize_normalized(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok().map(|p| strip_win_verbatim_prefix(&p))
}

/// Canonicalize `path` if it exists; otherwise canonicalize its deepest existing ancestor
/// and append the remaining non-existent path segments (handles symlinked `data_dir` when
/// subdirs such as `tasks/<id>/scratch` have not been created yet).
fn normalize_preserving_existing_ancestors(path: &Path) -> PathBuf {
    if let Some(canon) = canonicalize_normalized(path) {
        return canon;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Some(canon_parent) = canonicalize_normalized(parent) {
            let mut out = canon_parent;
            for seg in missing.into_iter().rev() {
                out.push(seg);
            }
            return out;
        }
        cur = parent;
    }
    strip_win_verbatim_prefix(path)
}

fn path_key_lowercase(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    s.trim_end_matches('/').to_ascii_lowercase()
}

fn path_starts_with_norm(target: &Path, root: &Path) -> bool {
    let t = path_key_lowercase(target);
    let r = path_key_lowercase(root);
    if r.is_empty() {
        return false;
    }
    t == r || t.starts_with(&format!("{r}/"))
}

fn home_dir_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .and_then(|p| canonicalize_normalized(&p).or(Some(p)))
}

fn is_forbidden_root_dir(root: &Path, data_dir: &Path) -> bool {
    let norm_root = canonicalize_normalized(root).unwrap_or_else(|| strip_win_verbatim_prefix(root));
    let key = path_key_lowercase(&norm_root);
    if key.is_empty() || key == "/" || (key.len() == 2 && key.ends_with(':')) {
        return true;
    }
    let norm_data = canonicalize_normalized(data_dir).unwrap_or_else(|| strip_win_verbatim_prefix(data_dir));
    if path_key_lowercase(&norm_data) == key {
        return true;
    }
    if let Some(home) = home_dir_path() {
        if path_key_lowercase(&home) == key {
            return true;
        }
    }
    is_sensitive_directory(&norm_root)
}

/// Safe subdirectories explicitly exempted under `<data_dir>`.
pub fn allowed_data_dir_subroots(
    data_dir: &Path,
    bot_id: &str,
    connector_id: &str,
    active_task_scratch_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut subs = Vec::new();
    if !bot_id.trim().is_empty() {
        subs.push(normalize_preserving_existing_ancestors(
            &data_dir.join("bots").join(bot_id).join("outbox"),
        ));
    }
    if !connector_id.trim().is_empty() {
        subs.push(normalize_preserving_existing_ancestors(
            &data_dir.join("connector-downloads").join(connector_id),
        ));
    }
    let tasks_prefix = data_dir.join("bots").join(bot_id).join("tasks");
    let norm_prefix = normalize_preserving_existing_ancestors(&tasks_prefix);
    for sd in active_task_scratch_dirs {
        let norm_sd = normalize_preserving_existing_ancestors(sd);
        if path_starts_with_norm(&norm_sd, &norm_prefix) && path_key_lowercase(&norm_sd) != path_key_lowercase(&norm_prefix) {
            subs.push(norm_sd);
        }
    }
    subs
}

/// Compute the allowlisted local media roots for a given Bot, connector, turn workspaces, and active tasks.
pub fn compute_allowed_roots(
    data_dir: &Path,
    c: &BotConfig,
    connector_id: &str,
    connector_cfg: Option<&Value>,
    turn_workspaces: Option<&HashSet<String>>,
    active_task_scratch_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_root = |p: PathBuf| {
        if p.as_os_str().is_empty() {
            return;
        }
        let norm = canonicalize_normalized(&p).unwrap_or_else(|| strip_win_verbatim_prefix(&p));
        let key = path_key_lowercase(&norm);
        if !key.is_empty() && seen.insert(key) {
            roots.push(norm);
        }
    };

    // 1. Bot configured workspaces (restricted to turn_workspaces if non-empty in an external turn)
    let filter_tw = turn_workspaces.filter(|tw| !tw.is_empty());
    for ws in &c.workspaces {
        let cwd = ws.cwd.trim();
        if cwd.is_empty() {
            continue;
        }
        if let Some(tw) = filter_tw {
            if !tw.contains(cwd) {
                continue;
            }
        }
        let p = PathBuf::from(cwd);
        if !is_forbidden_root_dir(&p, data_dir) {
            push_root(p);
        }
    }

    // 2-4. Explicit safe <data_dir> subroots (outbox, connector-downloads, active task scratch dirs)
    for sub in allowed_data_dir_subroots(data_dir, &c.id, connector_id, active_task_scratch_dirs) {
        push_root(sub);
    }

    // 5. Connector configured `allowedMediaRoots` (validated against forbidden roots)
    if let Some(cfg) = connector_cfg {
        for raw_root in parse_allowed_media_roots_config(cfg) {
            let raw_str = raw_root.to_string_lossy();
            if validate_raw_path_syntax(&raw_str).is_err() {
                continue;
            }
            if is_forbidden_root_dir(&raw_root, data_dir) {
                continue;
            }
            push_root(raw_root);
        }
    }

    roots
}

fn validate_raw_path_syntax(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("File path is empty");
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        bail!("File path contains forbidden control characters");
    }
    // Reject UNC paths (`\\server\share`, `//server/share`) and Windows device/verbatim namespaces (`\\.\`, `\\?\`).
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        bail!("UNC and Windows device paths are forbidden");
    }
    // Reject `..` traversal segments in raw input.
    for seg in trimmed.split(['/', '\\']) {
        if seg == ".." {
            bail!("Parent directory traversal (`..`) is forbidden in file path");
        }
    }
    // Reject NTFS Alternate Data Streams (`:` anywhere except the drive letter prefix `C:`).
    let bytes = trimmed.as_bytes();
    let after_drive = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &trimmed[2..]
    } else {
        trimmed
    };
    if after_drive.contains(':') {
        bail!("NTFS Alternate Data Streams (`:`) are forbidden in file path");
    }
    Ok(())
}

fn is_sensitive_directory(path: &Path) -> bool {
    let norm = path_key_lowercase(path);
    // System sensitive roots
    for prefix in ["/etc", "/proc", "/sys", "/dev"] {
        if norm == prefix || norm.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }
    // Path segment / suffix checks (case-insensitive)
    for bad in [
        "/.ssh",
        "/.aws",
        "/.gnupg",
        "/.kube",
        "/.docker",
        "/microsoft/credentials",
        "/microsoft/vault",
        "/system32/config",
        "/connector-secrets",
        "/bot-mcp-tickets",
        "/bot-memory-history",
    ] {
        if norm.ends_with(bad) || norm.contains(&format!("{bad}/")) {
            return true;
        }
    }
    false
}

fn is_sensitive_filename(file_name: &str) -> bool {
    // Strip trailing dots and ASCII whitespace (Windows trailing-dot/space normalization bypass)
    let clean = file_name.trim_end_matches(|c: char| c == '.' || c.is_ascii_whitespace());
    let lower = clean.to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    // Explicitly exempt harmless template files
    if matches!(
        lower.as_str(),
        ".env.example" | ".env.sample" | ".env.template" | "env.example"
    ) {
        return false;
    }
    if lower == ".env" || lower.starts_with(".env.") {
        return true;
    }
    if matches!(
        lower.as_str(),
        ".npmrc"
            | ".netrc"
            | ".git-credentials"
            | "master.key"
            | "soul.md"
            | "memory.md"
            | "settings.json"
            | "relay.json"
            | "connector-gateway.json"
    ) {
        return true;
    }
    if lower.starts_with("id_rsa")
        || lower.starts_with("id_ed25519")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_dsa")
    {
        return true;
    }
    if lower.contains("secret") || lower.contains("credential") {
        return true;
    }
    for ext in [
        ".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".db", ".db-wal", ".db-shm",
        ".sqlite", ".sqlite3", ".dpapi",
    ] {
        if lower.ends_with(ext) {
            return true;
        }
    }
    false
}

fn infer_kind_and_mime(name: &str, kind_hint: Option<&str>) -> (String, String) {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let (detected_kind, mime) = match ext.as_str() {
        "png" => ("image", "image/png"),
        "jpg" | "jpeg" => ("image", "image/jpeg"),
        "gif" => ("image", "image/gif"),
        "webp" => ("image", "image/webp"),
        "bmp" => ("image", "image/bmp"),
        "ico" => ("image", "image/x-icon"),
        "tif" | "tiff" => ("image", "image/tiff"),
        "heic" => ("image", "image/heic"),
        "opus" | "ogg" => ("audio", "audio/ogg"),
        "mp3" => ("audio", "audio/mpeg"),
        "wav" => ("audio", "audio/wav"),
        "m4a" => ("audio", "audio/mp4"),
        "mp4" => ("video", "video/mp4"),
        "mov" => ("video", "video/quicktime"),
        "webm" => ("video", "video/webm"),
        "pdf" => ("file", "application/pdf"),
        "txt" | "log" => ("file", "text/plain"),
        "md" => ("file", "text/markdown"),
        "csv" => ("file", "text/csv"),
        "json" => ("file", "application/json"),
        "zip" => ("file", "application/zip"),
        "doc" | "docx" => ("file", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xls" | "xlsx" => ("file", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "ppt" | "pptx" => ("file", "application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        _ => ("file", "application/octet-stream"),
    };
    let final_kind = match kind_hint.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("image") => "image",
        Some("audio") => "audio",
        Some("video") => "video",
        Some("file") => "file",
        _ => detected_kind,
    };
    (final_kind.to_string(), mime.to_string())
}

fn check_no_symlinks_under_root(root: &Path, target: &Path) -> Result<()> {
    if is_reparse_or_symlink(target) {
        bail!("Refusing symlink or reparse point target: {}", target.display());
    }
    let rel = target
        .strip_prefix(root)
        .map_err(|_| anyhow!("Target path is outside allowlisted root"))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                if is_reparse_or_symlink(&cur) {
                    bail!(
                        "Refusing symlink or NTFS reparse point along path: {}",
                        cur.display()
                    );
                }
            }
            Component::CurDir => {}
            _ => bail!("Invalid path component under allowlisted root"),
        }
    }
    Ok(())
}

/// Validate a local file against Layers 1, 2, and 4, returning a canonicalized snapshot + SHA-256.
#[allow(clippy::too_many_arguments)]
pub fn validate_local_file(
    raw_path: &str,
    data_dir: &Path,
    allowed_roots: &[PathBuf],
    allowed_data_subroots: &[PathBuf],
    kind_hint: Option<&str>,
    name_override: Option<&str>,
    max_image_bytes: u64,
    max_file_bytes: u64,
) -> Result<ValidatedAttachment> {
    validate_raw_path_syntax(raw_path)?;
    if allowed_roots.is_empty() {
        bail!("No allowlisted local media roots are configured for this Bot/connector");
    }

    let raw = PathBuf::from(raw_path.trim());
    if !raw.is_absolute() {
        bail!("Attachment file path must be an absolute path inside an allowlisted directory");
    }
    // Check raw target BEFORE canonicalize to reject symlinks/reparse points directly.
    if is_reparse_or_symlink(&raw) {
        bail!("Refusing symlink or reparse point file: {}", raw.display());
    }
    // Also reject if any ancestor under a matching raw root is a symlink/reparse point.
    for root in allowed_roots {
        if let Ok(rel) = raw.strip_prefix(root) {
            let mut cur = root.clone();
            for comp in rel.components() {
                if let Component::Normal(seg) = comp {
                    cur.push(seg);
                    if is_reparse_or_symlink(&cur) {
                        bail!("Refusing symlink or reparse point component: {}", cur.display());
                    }
                }
            }
        }
    }

    let canon_target = canonicalize_normalized(&raw)
        .ok_or_else(|| anyhow!("File does not exist or cannot be accessed: {}", raw.display()))?;

    // Layer 1: Must fall strictly inside at least one canonicalized allowlisted root.
    let mut matched_root: Option<PathBuf> = None;
    for root in allowed_roots {
        let Some(canon_root) = canonicalize_normalized(root) else {
            continue;
        };
        if path_starts_with_norm(&canon_target, &canon_root)
            && path_key_lowercase(&canon_target) != path_key_lowercase(&canon_root)
        {
            check_no_symlinks_under_root(&canon_root, &canon_target)?;
            matched_root = Some(canon_root);
            break;
        }
    }
    let matched_root = matched_root.ok_or_else(|| {
        anyhow!(
            "File `{}` is outside all allowlisted Bot workspaces and media directories",
            raw.display()
        )
    })?;

    // Layer 2a: Default-deny on entire `<data_dir>` except narrow safe subdirs (outbox, connector-downloads, active task scratch).
    let canon_data_dir = normalize_preserving_existing_ancestors(data_dir);
    if path_starts_with_norm(&canon_target, &canon_data_dir) {
        let in_safe_sub = allowed_data_subroots.iter().any(|sub| {
            let canon_sub = normalize_preserving_existing_ancestors(sub);
            path_starts_with_norm(&canon_target, &canon_sub)
                && path_key_lowercase(&canon_target) != path_key_lowercase(&canon_sub)
        });
        if !in_safe_sub {
            bail!(
                "Access denied: files inside Yi Console data directory `{}` are blocked by default",
                canon_data_dir.display()
            );
        }
    }

    // Layer 2b: Sensitive directories and sensitive filenames hard-denylist.
    if is_sensitive_directory(&canon_target) {
        bail!("Access denied: file is inside a protected sensitive directory");
    }
    let real_name = canon_target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("Invalid file name"))?
        .to_string();
    if is_sensitive_filename(&real_name) {
        bail!("Access denied: `{real_name}` matches the sensitive file denylist");
    }
    let display_name = name_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| real_name.clone());
    if is_sensitive_filename(&display_name) {
        bail!("Access denied: attachment name `{display_name}` matches the sensitive file denylist");
    }

    // Layer 4: Regular file check + size cap + streaming SHA-256.
    let meta = fs::symlink_metadata(&canon_target)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("Attachment path must be a regular non-symlink file");
    }
    let (kind, mime_type) = infer_kind_and_mime(&display_name, kind_hint);
    let max_bytes = if kind == "image" {
        max_image_bytes.min(max_file_bytes)
    } else {
        max_file_bytes
    };
    if meta.len() > max_bytes {
        bail!(
            "File `{display_name}` ({} bytes) exceeds maximum allowed size ({max_bytes} bytes for {kind})",
            meta.len()
        );
    }

    let mut file = File::open(&canon_target)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        bail!("Attachment target is not a regular file");
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            bail!("File `{display_name}` exceeded maximum allowed size ({max_bytes} bytes) while reading");
        }
        hasher.update(&buf[..n]);
    }
    let sha256 = format!("{:x}", hasher.finalize());

    let display_path = canon_target
        .strip_prefix(&matched_root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| display_name.clone());

    Ok(ValidatedAttachment {
        id: format!("att_{}", &sha256[..12]),
        kind,
        name: display_name,
        mime_type,
        size_bytes: total,
        canonical_path: canon_target.display().to_string(),
        display_path,
        sha256,
    })
}

/// Layer 5 TOCTOU replay check for approved `"reply"` / `"send"` interactions.
pub fn reverify_attachments_for_replay(
    snapshots: &[ValidatedAttachment],
    data_dir: &Path,
    allowed_roots: &[PathBuf],
    allowed_data_subroots: &[PathBuf],
) -> Result<Vec<Attachment>> {
    let mut out = Vec::with_capacity(snapshots.len());
    for snap in snapshots {
        let fresh = validate_local_file(
            &snap.canonical_path,
            data_dir,
            allowed_roots,
            allowed_data_subroots,
            Some(&snap.kind),
            Some(&snap.name),
            DEFAULT_MAX_IMAGE_BYTES,
            DEFAULT_MAX_FILE_BYTES,
        )?;
        if path_key_lowercase(Path::new(&fresh.canonical_path))
            != path_key_lowercase(Path::new(&snap.canonical_path))
        {
            bail!(
                "TOCTOU violation: attachment `{}` path changed before replay",
                snap.name
            );
        }
        if fresh.sha256 != snap.sha256 {
            bail!(
                "TOCTOU violation: attachment `{}` content changed while awaiting confirmation (expected sha256 {}..., got {}...)",
                snap.name,
                &snap.sha256[..8.min(snap.sha256.len())],
                &fresh.sha256[..8.min(fresh.sha256.len())]
            );
        }
        out.push(fresh.into_wire_attachment());
    }
    Ok(out)
}

/// Layer 5 TOCTOU replay check for approved `"tool"` interactions carrying local file uploads.
pub fn reverify_mcp_files_for_replay(
    snapshots: &[VerifiedLocalFile],
    arguments: &Value,
    data_dir: &Path,
    allowed_roots: &[PathBuf],
    allowed_data_subroots: &[PathBuf],
) -> Result<()> {
    for snap in snapshots {
        let arg_path = arguments
            .get(&snap.param_key)
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing verified file argument `{}` on replay", snap.param_key))?;
        let fresh = validate_local_file(
            arg_path,
            data_dir,
            allowed_roots,
            allowed_data_subroots,
            None,
            None,
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FILE_BYTES,
        )?;
        if path_key_lowercase(Path::new(&fresh.canonical_path))
            != path_key_lowercase(Path::new(&snap.canonical_path))
        {
            bail!(
                "TOCTOU violation: tool file argument `{}` resolved to a different path on replay",
                snap.param_key
            );
        }
        if fresh.sha256 != snap.sha256 {
            bail!(
                "TOCTOU violation: file `{}` changed while awaiting confirmation (expected sha256 {}..., got {}...)",
                snap.name,
                &snap.sha256[..8.min(snap.sha256.len())],
                &fresh.sha256[..8.min(fresh.sha256.len())]
            );
        }
    }
    Ok(())
}

/// Identify local-file argument keys on an MCP tool invocation using `annotations.yiLocalFileParams`
/// plus fallback parameter names for any non-read tool.
pub fn detect_local_file_params(tool_annotations: &Value, risk: &str, arguments: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    let Some(obj) = arguments.as_object() else {
        return keys;
    };
    if let Some(arr) = tool_annotations.get("yiLocalFileParams").and_then(Value::as_array) {
        for item in arr {
            if let Some(k) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if obj.get(k).and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty())
                    && !keys.iter().any(|x| x == k)
                {
                    keys.push(k.to_string());
                }
            }
        }
    }
    if risk != "read" {
        for &k in FALLBACK_LOCAL_FILE_PARAMS {
            if obj.get(k).and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty())
                && !keys.iter().any(|x| x == k)
            {
                keys.push(k.to_string());
            }
        }
    }
    keys
}

/// Check if an MCP tool call performs a sandboxed download/export to disk (forbidden in Look Around / dryRun).
pub fn is_sandbox_download_tool(tool_annotations: &Value, arguments: &Value) -> bool {
    if tool_annotations.get("yiSandboxDownload").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(actions) = tool_annotations
        .get("yiSandboxDownloadActions")
        .and_then(Value::as_array)
    {
        if let Some(act) = arguments.get("action").and_then(Value::as_str) {
            return actions.iter().any(|a| a.as_str() == Some(act));
        }
    }
    false
}

/// Safely remove `<data_dir>/<rel_segments>` ONLY if no segment under `data_dir` is a symlink or reparse point.
pub fn remove_dir_safe_under_data_dir(data_dir: &Path, rel_segments: &[&str]) {
    let mut cur = data_dir.to_path_buf();
    for seg in rel_segments {
        if seg.is_empty() || *seg == "." || *seg == ".." || seg.contains(['/', '\\', ':']) {
            return;
        }
        cur.push(seg);
        let Ok(md) = fs::symlink_metadata(&cur) else {
            return;
        };
        if is_reparse_or_symlink(&cur) || !md.is_dir() {
            return;
        }
    }
    let _ = fs::remove_dir_all(&cur);
}
