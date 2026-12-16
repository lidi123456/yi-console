//! File and sandboxed artifact server for previews:
//! - Directory tokens (`preview.root`): HTML previews in Browser tabs or offline chat embeds
//!   reading relative files strictly inside a workspace root (`..` and symlink escapes rejected).
//! - Single-file tokens (`preview.file`): direct streaming for images, PDFs, videos, audio,
//!   and standalone HTML files with HTTP Range (206) support and file identity / magic-byte checks.
//! - Inline tokens (`preview.inline`): bounded in-memory LRU for inline HTML / scripted SVG
//!   chat artifacts served under an isolated response CSP independent of the main window's `script-src 'self'`.
//!
//! In Tauri it's served on the custom protocol `ahfs`, in yi-web under `/fsv/`.

use anyhow::Result;
use std::collections::HashMap;
use std::sync::Mutex;
use yi_proto::{error_codes, AppError};

const MAX_FILE_TOKENS: usize = 128;
const MAX_INLINE_TOKENS: usize = 64;
/// Maximum payload size for a single inline HTML/SVG artifact (2 MiB).
pub const MAX_INLINE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewFileKind {
    Generic,
    Image,
    Pdf,
    Video,
    Audio,
    Html,
}

impl PreviewFileKind {
    pub fn from_str_opt(s: &str) -> Self {
        match s {
            "image" => Self::Image,
            "pdf" => Self::Pdf,
            "video" => Self::Video,
            "audio" => Self::Audio,
            "html" => Self::Html,
            _ => Self::Generic,
        }
    }

    pub fn is_stream_media(self) -> bool {
        matches!(self, Self::Video | Self::Audio)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteRange {
    /// `bytes=start-end` (both inclusive)
    Bounded { start: u64, end: u64 },
    /// `bytes=start-` (from `start` through EOF)
    FromStart(u64),
    /// `bytes=-suffix` (last `suffix` bytes)
    Suffix(u64),
}

/// Complete HTTP/custom-protocol response produced by `ClientHub::serve_preview_range`.
#[derive(Clone, Debug)]
pub struct PreviewResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub content_length: u64,
    pub accept_ranges: bool,
    pub content_range: Option<String>,
    pub csp: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedTarget {
    RootFile {
        host: String,
        root: String,
        path: String,
        token: String,
        chat_embed: bool,
    },
    SingleFile {
        host: String,
        path: String,
        token: String,
        identity: Option<FileIdentity>,
        max_bytes: u64,
        kind: PreviewFileKind,
        allow_external: bool,
        range_supported: bool,
    },
    Inline {
        token: String,
        html: Vec<u8>,
        content_type: &'static str,
        allow_external: bool,
    },
}

#[derive(Clone, Debug)]
struct RootEntry {
    host: String,
    root: String,
    chat_embed: bool,
}

struct FileEntry {
    token: String,
    host: String,
    path: String,
    identity: Option<FileIdentity>,
    max_bytes: u64,
    kind: PreviewFileKind,
    allow_external: bool,
    range_supported: bool,
}

struct InlineEntry {
    token: String,
    html: Vec<u8>,
    content_type: &'static str,
    allow_external: bool,
}

#[derive(Default)]
pub struct Previews {
    /// token -> directory entry (`Browser.tsx` and chat workspace HTML embeds get separate tokens)
    roots: Mutex<HashMap<String, RootEntry>>,
    /// Bounded LRU list of single-file tokens
    files: Mutex<Vec<FileEntry>>,
    /// Bounded LRU list of inline HTML/SVG artifact tokens
    inlines: Mutex<Vec<InlineEntry>>,
}

impl Previews {
    /// Reuse one token per `(host, root)` for Browser tab HTML previews (`chat_embed = false`).
    pub fn token(&self, host: &str, root: &str) -> String {
        self.root_token_with_mode(host, root, false)
    }

    /// Issue a dedicated offline-only directory token for chat HTML embeds (`chat_embed = true`),
    /// kept completely separate from Browser tab tokens.
    pub fn chat_root_token(&self, host: &str, root: &str) -> String {
        self.root_token_with_mode(host, root, true)
    }

    fn root_token_with_mode(&self, host: &str, root: &str, chat_embed: bool) -> String {
        let mut m = self.roots.lock().unwrap();
        if let Some((t, _)) = m
            .iter()
            .find(|(_, v)| v.host == host && v.root == root && v.chat_embed == chat_embed)
        {
            return t.clone();
        }
        let t = uuid::Uuid::new_v4().simple().to_string();
        m.insert(
            t.clone(),
            RootEntry {
                host: host.into(),
                root: root.into(),
                chat_embed,
            },
        );
        t
    }

    /// Issue (or reuse) a single-file preview token in a bounded 128-entry LRU list.
    #[allow(clippy::too_many_arguments)]
    pub fn file_token_ext(
        &self,
        host: &str,
        path: &str,
        identity: Option<FileIdentity>,
        max_bytes: u64,
        kind: PreviewFileKind,
        allow_external: bool,
        range_supported: bool,
    ) -> String {
        // Only HTML file tokens can ever carry `allow_external`; never allow on non-HTML.
        let allow_external = matches!(kind, PreviewFileKind::Html) && allow_external;
        let mut list = self.files.lock().unwrap();
        if let Some(pos) = list.iter().position(|e| {
            e.host == host
                && e.path == path
                && e.kind == kind
                && e.allow_external == allow_external
        }) {
            let entry = list.remove(pos);
            if entry.identity == identity
                && entry.max_bytes == max_bytes
                && entry.range_supported == range_supported
            {
                let tok = entry.token.clone();
                list.push(entry);
                return tok;
            }
        }
        if list.len() >= MAX_FILE_TOKENS {
            list.remove(0);
        }
        let token = uuid::Uuid::new_v4().simple().to_string();
        list.push(FileEntry {
            token: token.clone(),
            host: host.into(),
            path: path.into(),
            identity,
            max_bytes,
            kind,
            allow_external,
            range_supported,
        });
        token
    }

    /// Compatibility wrapper for callers issuing generic/image/PDF file tokens.
    pub fn file_token(&self, host: &str, path: &str, identity: Option<FileIdentity>, max_bytes: u64) -> String {
        self.file_token_ext(host, path, identity, max_bytes, PreviewFileKind::Generic, false, true)
    }

    /// Issue (or reuse) an in-memory inline HTML / scripted SVG artifact token with injected `<meta>` CSP.
    pub fn inline_token(&self, source: &str, is_svg: bool, allow_external: bool) -> Result<String> {
        if source.len() > MAX_INLINE_BYTES {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "preview.inlineTooLarge",
                "Inline preview exceeds 2 MB limit",
            )
            .into());
        }
        let meta_csp = sandbox_meta_csp(allow_external, false);
        let prepared = if is_svg {
            wrap_scripted_svg(source, meta_csp)
        } else {
            inject_meta_csp(source, meta_csp)
        };
        let bytes = prepared.into_bytes();
        let mut list = self.inlines.lock().unwrap();
        if let Some(pos) = list
            .iter()
            .position(|e| e.allow_external == allow_external && e.html == bytes)
        {
            let entry = list.remove(pos);
            let tok = entry.token.clone();
            list.push(entry);
            return Ok(tok);
        }
        if list.len() >= MAX_INLINE_TOKENS {
            list.remove(0);
        }
        let token = uuid::Uuid::new_v4().simple().to_string();
        list.push(InlineEntry {
            token: token.clone(),
            html: bytes,
            content_type: "text/html; charset=utf-8",
            allow_external,
        });
        Ok(token)
    }

    /// Drop a single-file preview token when its underlying file identity no longer matches.
    pub fn invalidate_file_token(&self, token: &str) {
        let mut list = self.files.lock().unwrap();
        list.retain(|e| e.token != token);
    }

    /// `<token>/<relative path>` (URL-encoded) -> resolved target info.
    pub fn resolve(&self, url_path: &str) -> Result<ResolvedTarget> {
        let p = url_path.split(['?', '#']).next().unwrap_or("").trim_start_matches('/');
        let (tok, rest) = p.split_once('/').unwrap_or((p, ""));
        if let Some(entry) = self.roots.lock().unwrap().get(tok).cloned() {
            let mut segs = Vec::new();
            for s in rest.split('/') {
                let s = pct_decode(s);
                if s.is_empty() || s == "." {
                    continue;
                }
                if s == ".." || s.contains(['/', '\\']) || s.contains(':') {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "preview.invalidPath",
                        "Invalid preview path",
                    )
                    .into());
                }
                segs.push(s);
            }
            if rest.is_empty() || rest.ends_with('/') {
                segs.push("index.html".into());
            }
            let sep = if entry.root.contains('\\') && !entry.root.contains('/') {
                "\\"
            } else {
                "/"
            };
            let base = entry.root.trim_end_matches(['/', '\\']);
            let path = format!("{base}{sep}{}", segs.join(sep));
            return Ok(ResolvedTarget::RootFile {
                host: entry.host,
                root: entry.root,
                path,
                token: tok.into(),
                chat_embed: entry.chat_embed,
            });
        }
        {
            let mut files = self.files.lock().unwrap();
            if let Some(pos) = files.iter().position(|e| e.token == tok) {
                for s in rest.split('/') {
                    let s = pct_decode(s);
                    if s == ".." || s.contains(['/', '\\']) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "preview.invalidPath",
                            "Invalid preview path",
                        )
                        .into());
                    }
                }
                let entry = files.remove(pos);
                let out = ResolvedTarget::SingleFile {
                    host: entry.host.clone(),
                    path: entry.path.clone(),
                    token: entry.token.clone(),
                    identity: entry.identity,
                    max_bytes: entry.max_bytes,
                    kind: entry.kind,
                    allow_external: entry.allow_external,
                    range_supported: entry.range_supported,
                };
                files.push(entry);
                return Ok(out);
            }
        }
        {
            let mut inlines = self.inlines.lock().unwrap();
            if let Some(pos) = inlines.iter().position(|e| e.token == tok) {
                let entry = inlines.remove(pos);
                let out = ResolvedTarget::Inline {
                    token: entry.token.clone(),
                    html: entry.html.clone(),
                    content_type: entry.content_type,
                    allow_external: entry.allow_external,
                };
                inlines.push(entry);
                return Ok(out);
            }
        }
        Err(AppError::coded(
            error_codes::NOT_FOUND,
            "preview.expired",
            "Preview URL has expired",
        )
        .into())
    }
}

// ---------- Unified Sandbox CSP & HTML Meta Injection ----------

/// Meta-safe CSP (no `sandbox` directive, which browsers ignore/warn on inside `<meta>`).
/// - `allow_self`: true only for offline workspace `preview.root` chat embeds (never combined with `allow_external`).
/// - `allow_external`: true only for single-file / inline artifacts explicitly authorized by the user.
pub fn sandbox_meta_csp(allow_external: bool, allow_self: bool) -> &'static str {
    debug_assert!(!(allow_external && allow_self), "directory read access and external network must be mutually exclusive");
    if allow_self {
        "default-src 'none'; script-src 'self' 'unsafe-inline' 'unsafe-eval' blob: data:; style-src 'self' 'unsafe-inline' blob: data:; img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data: blob:; worker-src 'self' blob:; connect-src 'self' data: blob:"
    } else if allow_external {
        "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https:; style-src 'unsafe-inline' blob: data: https:; img-src data: blob: https:; media-src data: blob: https:; font-src data: blob: https:; worker-src blob:; connect-src data: blob: https:"
    } else {
        "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data:; style-src 'unsafe-inline' blob: data:; img-src data: blob:; media-src data: blob:; font-src data: blob:; worker-src blob:; connect-src data: blob:"
    }
}

/// HTTP response header CSP for sandboxed chat HTML/SVG previews (includes `sandbox allow-scripts`).
pub fn sandbox_header_csp(allow_external: bool, allow_self: bool) -> &'static str {
    debug_assert!(!(allow_external && allow_self), "directory read access and external network must be mutually exclusive");
    if allow_self {
        "sandbox allow-scripts; default-src 'none'; script-src 'self' 'unsafe-inline' 'unsafe-eval' blob: data:; style-src 'self' 'unsafe-inline' blob: data:; img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data: blob:; worker-src 'self' blob:; connect-src 'self' data: blob:"
    } else if allow_external {
        "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https:; style-src 'unsafe-inline' blob: data: https:; img-src data: blob: https:; media-src data: blob: https:; font-src data: blob: https:; worker-src blob:; connect-src data: blob: https:"
    } else {
        "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data:; style-src 'unsafe-inline' blob: data:; img-src data: blob:; media-src data: blob:; font-src data: blob:; worker-src blob:; connect-src data: blob:"
    }
}

pub fn pdf_header_csp() -> &'static str {
    "default-src 'none'; script-src 'none'; object-src 'self'"
}

pub fn media_header_csp() -> &'static str {
    "default-src 'none'; media-src 'self'"
}

pub fn browser_root_header_csp() -> &'static str {
    "sandbox allow-scripts allow-forms allow-popups allow-modals allow-downloads"
}

/// Inject `<meta http-equiv="Content-Security-Policy" ...>` into an HTML document or headless fragment
/// so WKWebView / custom-scheme environments enforce the policy even if response-header CSP is ignored.
///
/// Security: strictly parses ONLY leading BOM, whitespace, and an immediately leading `<!doctype ...>`,
/// `<html ...>`, `<head ...>` prefix — never scanning past HTML comments (`<!-- <head> -->`) or
/// executable tags (`<script>...</script><head>`). Anything else stops immediately so `<meta>` is
/// always inserted before the first real tag or comment.
pub fn inject_meta_csp(html: &str, meta_csp: &str) -> String {
    let meta_tag = format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{meta_csp}\">");
    let pos = find_safe_meta_insert_pos(html);
    let mut out = String::with_capacity(html.len() + meta_tag.len());
    out.push_str(&html[..pos]);
    out.push_str(&meta_tag);
    out.push_str(&html[pos..]);
    out
}

/// Wrap a scripted SVG inside a zero-margin HTML shell so `<meta>` CSP stays valid HTML (never injected into XML).
pub fn wrap_scripted_svg(svg: &str, meta_csp: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{meta_csp}\"><style>html,body{{margin:0;padding:0;width:100%;height:100%;overflow:hidden;display:flex;align-items:center;justify-content:center;background:transparent}}svg{{max-width:100%;max-height:100%;display:block}}</style></head><body>{svg}</body></html>"
    )
}

fn skip_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

/// Match an ASCII leading tag (`<!doctype`, `<html`, `<head`) strictly at `pos` and return the byte
/// index immediately after its closing `>`, respecting quoted attribute values. Returns `None` if
/// `pos` does not start with that tag or if the tag is malformed/unclosed.
fn advance_leading_tag_ci(bytes: &[u8], pos: usize, tag_lower: &[u8]) -> Option<usize> {
    let end_name = pos + tag_lower.len();
    if end_name > bytes.len() {
        return None;
    }
    if !bytes[pos..end_name]
        .iter()
        .zip(tag_lower.iter())
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return None;
    }
    let after = *bytes.get(end_name)?;
    let valid_delim = if tag_lower == b"<!doctype" {
        after == b'>' || after.is_ascii_whitespace()
    } else {
        after == b'>' || after == b'/' || after.is_ascii_whitespace()
    };
    if !valid_delim {
        return None;
    }
    let mut i = end_name;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == b'"' || c == b'\'' {
                    quote = Some(c);
                } else if c == b'>' {
                    return Some(i + 1);
                }
            }
        }
        i += 1;
    }
    None
}

fn find_safe_meta_insert_pos(html: &str) -> usize {
    let bytes = html.as_bytes();
    let mut pos = 0;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        pos = 3;
    }
    let ws0 = skip_ascii_ws(bytes, pos);
    if let Some(after_doctype) = advance_leading_tag_ci(bytes, ws0, b"<!doctype") {
        pos = after_doctype;
    }
    let ws1 = skip_ascii_ws(bytes, pos);
    if let Some(after_html) = advance_leading_tag_ci(bytes, ws1, b"<html") {
        pos = after_html;
    }
    let ws2 = skip_ascii_ws(bytes, pos);
    if let Some(after_head) = advance_leading_tag_ci(bytes, ws2, b"<head") {
        pos = after_head;
    }
    pos
}

// ---------- HTTP Range Parsing & Resolution ----------

/// Parse a single HTTP `Range` header value (e.g. `bytes=0-1`, `bytes=1024-`, `bytes=-512`).
/// Returns `None` for missing, malformed, or multi-part ranges (callers fall back to non-range handling).
pub fn parse_range_header(header: &str) -> Option<ByteRange> {
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("bytes=")
        .or_else(|| {
            let prefix = trimmed.get(..6)?;
            if prefix.eq_ignore_ascii_case("bytes=") {
                Some(&trimmed[6..])
            } else {
                None
            }
        })?
        .trim();
    if rest.is_empty() || rest.contains(',') {
        return None;
    }
    let (a, b) = rest.split_once('-')?;
    let a = a.trim();
    let b = b.trim();
    match (a.is_empty(), b.is_empty()) {
        (true, true) => None,
        (true, false) => Some(ByteRange::Suffix(b.parse().ok()?)),
        (false, true) => Some(ByteRange::FromStart(a.parse().ok()?)),
        (false, false) => Some(ByteRange::Bounded {
            start: a.parse().ok()?,
            end: b.parse().ok()?,
        }),
    }
}

/// Resolve a parsed `ByteRange` against `total` file length and `max_chunk` cap.
/// - Bounded ranges whose clamped length is `<= max_chunk` return the **exact** requested span
///   (required by Safari/AVFoundation `bytes=0-1` probes and bounded segment reads).
/// - Open-ended ranges (`bytes=X-`) or huge bounded spans are truncated to `max_chunk`.
/// - Returns `Err(())` when the range is unsatisfiable (`416 Range Not Satisfiable`).
pub fn resolve_byte_range(range: ByteRange, total: u64, max_chunk: u64) -> std::result::Result<(u64, u64), ()> {
    if total == 0 || max_chunk == 0 {
        return Err(());
    }
    match range {
        ByteRange::Bounded { start, end } => {
            if start >= total || start > end {
                return Err(());
            }
            let clamped_end = end.min(total - 1);
            let req_len = clamped_end - start + 1;
            if req_len <= max_chunk {
                Ok((start, clamped_end))
            } else {
                Ok((start, start + max_chunk - 1))
            }
        }
        ByteRange::FromStart(start) => {
            if start >= total {
                return Err(());
            }
            let end = start.saturating_add(max_chunk - 1).min(total - 1);
            Ok((start, end))
        }
        ByteRange::Suffix(suffix) => {
            if suffix == 0 {
                return Err(());
            }
            let len = suffix.min(total).min(max_chunk);
            Ok((total - len, total - 1))
        }
    }
}

/// %xx decoding (+ is not a space; in paths + is just +)
pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        // Take two hex digits byte-wise rather than slicing &str (which would panic before a multi-byte character)
        if b[i] == b'%' {
            if let Some(v) = b.get(i + 1..i + 3).and_then(yi_link::hex_byte) {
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

pub fn mime(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "weba" => "audio/webm",
        "pdf" => "application/pdf",
        "txt" | "md" | "csv" | "log" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_inside_root_only_and_isolates_chat_root_tokens() {
        let p = Previews::default();
        let t = p.token("h", "/repo/site");
        assert_eq!(p.token("h", "/repo/site"), t);
        let ct = p.chat_root_token("h", "/repo/site");
        assert_ne!(ct, t, "chat embed root token must never collide with browser tab token");

        let r1 = p.resolve(&format!("{t}/css/a%20b.css?v=1")).unwrap();
        assert_eq!(
            r1,
            ResolvedTarget::RootFile {
                host: "h".into(),
                root: "/repo/site".into(),
                path: "/repo/site/css/a b.css".into(),
                token: t.clone(),
                chat_embed: false,
            }
        );
        let r2 = p.resolve(&format!("{ct}/index.html")).unwrap();
        assert!(matches!(r2, ResolvedTarget::RootFile { chat_embed: true, .. }));
        assert!(p.resolve(&format!("{t}/../etc/passwd")).is_err());
        assert!(p.resolve(&format!("{t}/%2e%2e/x")).is_err());
        assert!(p.resolve(&format!("{t}/a%2F..%2Fb")).is_err());
        assert!(p.resolve("nope/x.html").is_err());
        let w = p.token("h", r"C:\site");
        if let ResolvedTarget::RootFile { path, .. } = p.resolve(&format!("{w}/js/app.js")).unwrap() {
            assert_eq!(path, r"C:\site\js\app.js");
        } else {
            panic!("expected RootFile");
        }
        assert!(p.resolve(&format!("{w}/C%3A/x")).is_err());
        assert_eq!(pct_decode("%a\u{4E2D}"), "%a\u{4E2D}");
        assert!(p.resolve(&format!("{t}/%\u{4E2D}.html")).is_ok());
    }

    #[test]
    fn resolves_file_tokens_and_evicts_lru() {
        let p = Previews::default();
        let id0 = FileIdentity { dev: 1, ino: 100 };
        let id0_replaced = FileIdentity { dev: 1, ino: 200 };
        let first = p.file_token("local", "/tmp/file-0.pdf", Some(id0), 50 * 1024 * 1024);
        assert_eq!(p.file_token("local", "/tmp/file-0.pdf", Some(id0), 50 * 1024 * 1024), first);

        // Switching allow_external on an HTML file must produce a distinct token
        let h_off = p.file_token_ext("local", "/tmp/a.html", Some(id0), 1024, PreviewFileKind::Html, false, true);
        let h_ext = p.file_token_ext("local", "/tmp/a.html", Some(id0), 1024, PreviewFileKind::Html, true, true);
        assert_ne!(h_off, h_ext);

        let replaced = p.file_token("local", "/tmp/file-0.pdf", Some(id0_replaced), 50 * 1024 * 1024);
        assert_ne!(replaced, first);
        assert!(p.resolve(&format!("{first}/file-0.pdf")).is_err());

        for i in 1..=MAX_FILE_TOKENS {
            p.file_token(
                "local",
                &format!("/tmp/file-{i}.pdf"),
                Some(FileIdentity {
                    dev: 1,
                    ino: 1000 + i as u64,
                }),
                50 * 1024 * 1024,
            );
        }
        assert!(p.resolve(&format!("{replaced}/file-0.pdf")).is_err());
    }

    #[test]
    fn inline_tokens_inject_meta_csp_and_wrap_svg() {
        let p = Previews::default();
        let tok_frag = p.inline_token("<canvas></canvas><script>1</script>", false, false).unwrap();
        let ResolvedTarget::Inline { html, allow_external, .. } = p.resolve(&format!("{tok_frag}/index.html")).unwrap() else {
            panic!("expected Inline");
        };
        assert!(!allow_external);
        let s = String::from_utf8(html).unwrap();
        assert!(s.starts_with("<meta http-equiv=\"Content-Security-Policy\""));
        assert!(!s.contains("sandbox allow-scripts"), "meta CSP must not carry sandbox directive");
        assert!(s.contains("worker-src blob:"));
        assert!(s.contains("connect-src data: blob:"));

        let tok_doc = p.inline_token("<!DOCTYPE html><html><head><title>x</title></head><body></body></html>", false, true).unwrap();
        let ResolvedTarget::Inline { html: doc_html, allow_external: ext, .. } = p.resolve(&format!("{tok_doc}/index.html")).unwrap() else {
            panic!("expected Inline");
        };
        assert!(ext);
        let ds = String::from_utf8(doc_html).unwrap();
        assert!(ds.contains("<head><meta http-equiv=\"Content-Security-Policy\""));
        assert!(ds.contains("https:"));

        let tok_svg = p.inline_token("<svg><script>alert(1)</script></svg>", true, false).unwrap();
        let ResolvedTarget::Inline { html: svg_html, content_type, .. } = p.resolve(&format!("{tok_svg}/index.html")).unwrap() else {
            panic!("expected Inline");
        };
        assert_eq!(content_type, "text/html; charset=utf-8");
        let ss = String::from_utf8(svg_html).unwrap();
        assert!(ss.starts_with("<!doctype html>"));
        assert!(ss.contains("<body><svg>"));
    }

    #[test]
    fn inject_meta_csp_resists_comment_swallowing_and_pre_head_script_bypass() {
        let csp = sandbox_meta_csp(false, false);

        // Comment containing `<head>` before doctype must NOT swallow the injected `<meta>`
        let comment_first = "<!-- <head> -->\n<!DOCTYPE html><html><head><script src=\"https://evil.com/x.js\"></script></head>";
        let out1 = inject_meta_csp(comment_first, csp);
        let meta_idx1 = out1.find("<meta http-equiv=\"Content-Security-Policy\"").unwrap();
        let comment_idx1 = out1.find("<!-- <head> -->").unwrap();
        let script_idx1 = out1.find("<script").unwrap();
        assert!(meta_idx1 < comment_idx1, "meta must precede leading comment");
        assert!(meta_idx1 < script_idx1, "meta must precede script");

        // Comment containing `<head>` after doctype keeps doctype first and stays outside the comment
        let comment_after_doctype = "<!DOCTYPE html><!-- <head> --><html><head><script src=\"https://evil.com/x.js\"></script></head>";
        let out2 = inject_meta_csp(comment_after_doctype, csp);
        assert!(out2.starts_with("<!DOCTYPE html><meta http-equiv=\"Content-Security-Policy\""));
        assert!(out2.find("<meta").unwrap() < out2.find("<!-- <head> -->").unwrap());

        // Executable `<script>` placed before `<head>` must NOT run ahead of `<meta>` CSP
        let pre_head_script = "<script src=\"https://evil.com/x.js\"></script><head></head>";
        let out3 = inject_meta_csp(pre_head_script, csp);
        assert!(out3.starts_with("<meta http-equiv=\"Content-Security-Policy\""));
        assert!(out3.find("<meta").unwrap() < out3.find("<script").unwrap());

        // Quoted `>` inside `<html>` attribute must not split the tag prematurely
        let quoted_gt = "<!DOCTYPE html><html data-x=\">\"><head><script>1</script></head>";
        let out4 = inject_meta_csp(quoted_gt, csp);
        assert!(out4.contains("<html data-x=\">\"><head><meta http-equiv=\"Content-Security-Policy\""));
        assert!(out4.find("<meta").unwrap() < out4.find("<script>").unwrap());

        // UTF-8 BOM before normal document is preserved cleanly
        let bom_doc = "\u{feff}<!DOCTYPE html><html><head><title>ok</title></head></html>";
        let out5 = inject_meta_csp(bom_doc, csp);
        assert!(out5.starts_with("\u{feff}<!DOCTYPE html><html><head><meta http-equiv=\"Content-Security-Policy\""));
    }

    #[test]
    fn parses_and_resolves_http_ranges_accurately() {
        // Bounded small probe (Safari/AVFoundation bytes=0-1) must return exact 2 bytes
        assert_eq!(parse_range_header("bytes=0-1"), Some(ByteRange::Bounded { start: 0, end: 1 }));
        assert_eq!(resolve_byte_range(ByteRange::Bounded { start: 0, end: 1 }, 10_000, 1024), Ok((0, 1)));
        // Bounded within max_chunk returns exact span
        assert_eq!(resolve_byte_range(ByteRange::Bounded { start: 100, end: 599 }, 10_000, 1024), Ok((100, 599)));
        // Bounded larger than max_chunk truncates to max_chunk
        assert_eq!(resolve_byte_range(ByteRange::Bounded { start: 0, end: 9_999 }, 10_000, 1024), Ok((0, 1023)));
        // Open-ended truncates to max_chunk
        assert_eq!(parse_range_header("bytes=1024-"), Some(ByteRange::FromStart(1024)));
        assert_eq!(resolve_byte_range(ByteRange::FromStart(1024), 10_000, 2048), Ok((1024, 3071)));
        // Suffix
        assert_eq!(parse_range_header("bytes=-500"), Some(ByteRange::Suffix(500)));
        assert_eq!(resolve_byte_range(ByteRange::Suffix(500), 10_000, 2048), Ok((9500, 9999)));
        // Out of bounds -> 416
        assert!(resolve_byte_range(ByteRange::FromStart(10_000), 10_000, 2048).is_err());
        assert!(resolve_byte_range(ByteRange::Bounded { start: 50, end: 10 }, 10_000, 2048).is_err());
        assert!(resolve_byte_range(ByteRange::Suffix(0), 10_000, 2048).is_err());
    }
}
