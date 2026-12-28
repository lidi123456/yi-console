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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotebookShellKind {
    Plotly,
    Vega,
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
    /// Persistent read-only sandbox shell for interactive Notebook visualizations (Plotly / Vega-Lite).
    /// Served directly outside the 64-slot `inlines` LRU so shells are never evicted and never uploaded over RPC.
    NotebookShell {
        kind: NotebookShellKind,
        allow_external: bool,
    },
    /// Persistent offline PDF.js sandbox shell (`_pdf-shell/viewer.html`), served outside the inline LRU
    /// under strict `sandbox allow-scripts` opaque-origin CSP with zero external network access.
    PdfShell,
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
        if let Some(shell_name) = p.strip_prefix("_nb-shell/") {
            return match shell_name {
                "plotly.html" => Ok(ResolvedTarget::NotebookShell {
                    kind: NotebookShellKind::Plotly,
                    allow_external: false,
                }),
                "plotly-cdn.html" => Ok(ResolvedTarget::NotebookShell {
                    kind: NotebookShellKind::Plotly,
                    allow_external: true,
                }),
                "vega.html" => Ok(ResolvedTarget::NotebookShell {
                    kind: NotebookShellKind::Vega,
                    allow_external: false,
                }),
                "vega-cdn.html" => Ok(ResolvedTarget::NotebookShell {
                    kind: NotebookShellKind::Vega,
                    allow_external: true,
                }),
                _ => Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "preview.expired",
                    "Unknown notebook shell route",
                )
                .into()),
            };
        }
        if let Some(pdf_name) = p.strip_prefix("_pdf-shell/") {
            return match pdf_name {
                "viewer.html" => Ok(ResolvedTarget::PdfShell),
                _ => Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "preview.expired",
                    "Unknown PDF shell route",
                )
                .into()),
            };
        }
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

/// Narrow origin-pinned `<meta>` CSP for persistent Notebook visualization shells.
/// Offline shells are identical to `sandbox_meta_csp(false, false)`.
/// CDN-enabled shells pin `script-src` to their single visualization CDN origin while keeping
/// `connect-src`, `img-src`, `media-src`, `style-src`, and `font-src` strictly offline (`data:`/`blob:`)
/// so untrusted chart specs cannot exfiltrate data to arbitrary HTTPS origins.
pub fn notebook_shell_meta_csp(kind: NotebookShellKind, allow_external: bool) -> &'static str {
    if !allow_external {
        return sandbox_meta_csp(false, false);
    }
    match kind {
        NotebookShellKind::Plotly => {
            "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https://cdn.plot.ly; style-src 'unsafe-inline' blob: data:; img-src data: blob:; media-src data: blob:; font-src data: blob:; worker-src blob:; connect-src data: blob:"
        }
        NotebookShellKind::Vega => {
            "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https://cdn.jsdelivr.net; style-src 'unsafe-inline' blob: data:; img-src data: blob:; media-src data: blob:; font-src data: blob:; worker-src blob:; connect-src data: blob:"
        }
    }
}

/// Narrow origin-pinned HTTP response header CSP for persistent Notebook visualization shells.
pub fn notebook_shell_header_csp(kind: NotebookShellKind, allow_external: bool) -> &'static str {
    if !allow_external {
        return sandbox_header_csp(false, false);
    }
    match kind {
        NotebookShellKind::Plotly => {
            "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https://cdn.plot.ly; style-src 'unsafe-inline' blob: data:; img-src data: blob:; media-src data: blob:; font-src data: blob:; worker-src blob:; connect-src data: blob:"
        }
        NotebookShellKind::Vega => {
            "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https://cdn.jsdelivr.net; style-src 'unsafe-inline' blob: data:; img-src data: blob:; media-src data: blob:; font-src data: blob:; worker-src blob:; connect-src data: blob:"
        }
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

/// Render a persistent read-only sandbox shell HTML for interactive Notebook visualizations.
/// Data/spec is never embedded in the URL or LRU: the host sends `{ type: 'yi-nb-render', channelId, theme, spec }`
/// over `postMessage` after the shell posts `{ type: 'yi-nb-ready', channelId }`, and the shell reports height via
/// `{ type: 'yi-nb-height', channelId, height }`.
pub fn render_notebook_shell(kind: NotebookShellKind, allow_external: bool) -> Vec<u8> {
    let meta_csp = notebook_shell_meta_csp(kind, allow_external);
    let kind_str = match kind {
        NotebookShellKind::Plotly => "plotly",
        NotebookShellKind::Vega => "vega",
    };
    let cdn_scripts = match (kind, allow_external) {
        (NotebookShellKind::Plotly, true) => {
            r#"<script src="https://cdn.plot.ly/plotly-2.35.2.min.js" crossorigin="anonymous" referrerpolicy="no-referrer" defer></script>"#
        }
        (NotebookShellKind::Vega, true) => {
            r#"<script src="https://cdn.jsdelivr.net/npm/vega@5.30.0" crossorigin="anonymous" referrerpolicy="no-referrer" defer></script><script src="https://cdn.jsdelivr.net/npm/vega-lite@5.21.0" crossorigin="anonymous" referrerpolicy="no-referrer" defer></script><script src="https://cdn.jsdelivr.net/npm/vega-embed@6.26.0" crossorigin="anonymous" referrerpolicy="no-referrer" defer></script>"#
        }
        _ => "",
    };
    let html = format!(
        r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="{meta_csp}">
<style>
  * {{ box-sizing: border-box; }}
  html, body {{ margin: 0; padding: 0; background: transparent; font-family: system-ui, -apple-system, sans-serif; color: #1f2328; overflow-x: hidden; }}
  body.dark {{ color: #e6edf3; }}
  #root {{ width: 100%; min-height: 180px; padding: 8px; }}
  .nb-chart-title {{ font-size: 13px; font-weight: 600; text-align: center; margin: 2px 0 6px; }}
  .nb-chart-meta {{ font-size: 11px; opacity: 0.72; text-align: center; margin-top: 4px; }}
  .nb-chart-tip {{ position: fixed; pointer-events: none; padding: 4px 8px; border-radius: 5px; font-size: 11px; background: rgba(17,24,39,0.92); color: #fff; white-space: nowrap; z-index: 99; display: none; }}
  svg.nb-svg {{ width: 100%; height: auto; display: block; }}
  .nb-legend {{ display: flex; flex-wrap: wrap; gap: 10px; justify-content: center; margin-top: 6px; font-size: 11px; }}
  .nb-leg-item {{ display: inline-flex; align-items: center; gap: 4px; cursor: pointer; user-select: none; }}
  .nb-leg-item.off {{ opacity: 0.35; text-decoration: line-through; }}
  .nb-leg-dot {{ width: 8px; height: 8px; border-radius: 2px; display: inline-block; }}
</style>
{cdn_scripts}
</head>
<body>
<div id="root"></div>
<div id="tip" class="nb-chart-tip"></div>
<script>
(function() {{
  var KIND = "{kind_str}";
  var ALLOW_EXT = {allow_external};
  var PALETTE = ["#2563eb","#ea580c","#16a34a","#9333ea","#e11d48","#0891b2","#ca8a04","#4f46e5"];
  var COLOR_RE = /^(#[0-9a-fA-F]{{3,8}}|(?:rgb|hsl)a?\(\s*\d{{1,3}}%?(?:\s*,\s*\d{{1,3}}%?){{2}}(?:\s*,\s*(?:0|1|0?\.\d+))?\s*\)|[a-zA-Z]{{1,24}})$/;
  var channelId = "";
  var lastSpec = null;
  var lastTheme = "light";
  var hiddenSeries = {{}};
  var renderedExternal = false;
  var root = document.getElementById("root");
  var tip = document.getElementById("tip");

  function post(msg) {{
    try {{ window.parent.postMessage(msg, "*"); }} catch (e) {{}}
  }}
  function reportHeight() {{
    var rect = root.getBoundingClientRect ? root.getBoundingClientRect() : null;
    var rawH = (rect && rect.height > 0 ? rect.height : root.scrollHeight) || 240;
    var h = Math.max(120, Math.min(1600, Math.ceil(rawH)));
    if (channelId) post({{ type: "yi-nb-height", channelId: channelId, height: h }});
  }}
  var ro = typeof ResizeObserver !== "undefined" ? new ResizeObserver(function() {{ reportHeight(); }}) : null;
  if (ro) ro.observe(root);

  function esc(s) {{
    return String(s == null ? "" : s)
      .replace(/&/g,"&amp;")
      .replace(/</g,"&lt;")
      .replace(/>/g,"&gt;")
      .replace(/"/g,"&quot;")
      .replace(/'/g,"&#39;");
  }}
  function safeColor(raw, fallback) {{
    if (typeof raw !== "string") return fallback;
    var t = raw.trim();
    return COLOR_RE.test(t) ? t : fallback;
  }}
  function traceColor(tr, idx) {{
    var fb = PALETTE[idx % PALETTE.length];
    if (!tr || typeof tr !== "object") return fb;
    var mc = tr.marker && typeof tr.marker === "object" ? tr.marker.color : null;
    var lc = tr.line && typeof tr.line === "object" ? tr.line.color : null;
    return safeColor(mc, safeColor(lc, fb));
  }}
  function arrayMinMax(arr) {{
    var minV = Infinity, maxV = -Infinity;
    for (var i = 0; i < arr.length; i++) {{
      var v = arr[i];
      if (v < minV) minV = v;
      if (v > maxV) maxV = v;
    }}
    return [minV, maxV];
  }}
  function showTip(ev, text) {{
    tip.textContent = text;
    tip.style.display = "block";
    tip.style.left = Math.min(window.innerWidth - 160, ev.clientX + 10) + "px";
    tip.style.top = Math.max(4, ev.clientY - 28) + "px";
  }}
  function hideTip() {{ tip.style.display = "none"; }}

  function renderOfflinePlotly(plotSpec) {{
    var traces = Array.isArray(plotSpec && plotSpec.data) ? plotSpec.data : [];
    var layout = (plotSpec && plotSpec.layout && typeof plotSpec.layout === "object") ? plotSpec.layout : {{}};
    var dark = lastTheme === "dark";
    var axisColor = dark ? "#9ca3af" : "#6b7280";
    var gridColor = dark ? "rgba(255,255,255,0.1)" : "rgba(0,0,0,0.08)";
    var titleText = typeof layout.title === "string" ? layout.title : (layout.title && typeof layout.title.text === "string" ? layout.title.text : "");
    var W = 680, H = 340, padL = 56, padR = 24, padT = 18, padB = 40;
    var plotW = W - padL - padR, plotH = H - padT - padB;
    var extLabel = KIND === "vega" ? "Vega-Embed" : "Plotly.js";

    var firstPie = traces.find(function(t) {{ return t && t.type === "pie"; }});
    if (firstPie) {{
      var vals = Array.isArray(firstPie.values) ? firstPie.values.map(Number) : [];
      var labels = Array.isArray(firstPie.labels) ? firstPie.labels : vals.map(function(_, i) {{ return "#" + (i + 1); }});
      var sum = 0;
      for (var pi = 0; pi < vals.length; pi++) {{
        if (isFinite(vals[pi]) && vals[pi] > 0) sum += vals[pi];
      }}
      if (sum <= 0) {{
        root.innerHTML = '<div class="nb-chart-meta">Empty pie chart data — enable external ' + extLabel + ' for full rendering.</div>';
        reportHeight();
        return;
      }}
      var cx = W / 2, cy = H / 2, r = Math.min(plotW, plotH) * 0.42;
      var ang = -Math.PI / 2;
      var paths = "";
      for (var i = 0; i < vals.length; i++) {{
        var v = isFinite(vals[i]) && vals[i] > 0 ? vals[i] : 0;
        if (v <= 0) continue;
        var sweep = (v / sum) * Math.PI * 2;
        var col = esc(PALETTE[i % PALETTE.length]);
        var tipText = esc(String(labels[i] != null ? labels[i] : ("#" + (i + 1))) + ": " + v + " (" + (v * 100 / sum).toFixed(1) + "%)");
        if (sweep >= Math.PI * 2 - 1e-6) {{
          paths += '<circle cx="' + cx + '" cy="' + cy + '" r="' + r + '" fill="' + col + '" data-tip="' + tipText + '"/>';
        }} else {{
          var x1 = cx + r * Math.cos(ang), y1 = cy + r * Math.sin(ang);
          var x2 = cx + r * Math.cos(ang + sweep), y2 = cy + r * Math.sin(ang + sweep);
          var large = sweep > Math.PI ? 1 : 0;
          paths += '<path d="M' + cx + ',' + cy + ' L' + x1 + ',' + y1 + ' A' + r + ',' + r + ' 0 ' + large + ',1 ' + x2 + ',' + y2 + ' Z" fill="' + col + '" data-tip="' + tipText + '"/>';
        }}
        ang += sweep;
      }}
      root.innerHTML = (titleText ? '<div class="nb-chart-title">' + esc(titleText) + '</div>' : '') +
        '<svg class="nb-svg" viewBox="0 0 ' + W + ' ' + H + '">' + paths + '</svg>';
      bindTips();
      reportHeight();
      return;
    }}

    var legendHtml = traces.length > 1 ? '<div class="nb-legend">' + traces.map(function(tr, i) {{
      var col = esc(traceColor(tr, i));
      return '<span class="nb-leg-item' + (hiddenSeries[i] ? ' off' : '') + '" data-series="' + i + '"><span class="nb-leg-dot" style="background:' + col + '"></span>' + esc((tr && tr.name) || ("Trace " + (i + 1))) + '</span>';
    }}).join("") + '</div>' : '';

    var allX = [], allY = [], xCats = [];
    var xIsCat = false;
    var hasVisibleTrace = false;
    traces.forEach(function(tr, idx) {{
      if (!tr || hiddenSeries[idx]) return;
      hasVisibleTrace = true;
      var xs = Array.isArray(tr.x) ? tr.x : (Array.isArray(tr.y) ? tr.y.map(function(_, i) {{ return i; }}) : []);
      var ys = Array.isArray(tr.y) ? tr.y : [];
      for (var i = 0; i < xs.length; i++) {{
        var xv = xs[i];
        if (typeof xv === "string" && isNaN(Number(xv))) {{
          xIsCat = true;
          if (xCats.indexOf(xv) < 0) xCats.push(xv);
        }} else {{
          var xn = Number(xv);
          if (isFinite(xn)) allX.push(xn);
        }}
      }}
      for (var j = 0; j < ys.length; j++) {{
        var yn = Number(ys[j]);
        if (isFinite(yn)) allY.push(yn);
      }}
    }});
    if (!allY.length) {{
      var msg = traces.length > 0 && !hasVisibleTrace
        ? "All series hidden — click a legend item below to show it again."
        : "Interactive chart data (" + traces.length + " trace(s)) — enable external " + extLabel + " for full rendering.";
      root.innerHTML = (titleText ? '<div class="nb-chart-title">' + esc(titleText) + '</div>' : '') +
        '<div class="nb-chart-meta">' + esc(msg) + '</div>' + legendHtml;
      bindLegend(plotSpec);
      reportHeight();
      return;
    }}
    var yMM = arrayMinMax(allY);
    var minY = yMM[0], maxY = yMM[1];
    if (traces.some(function(t, i) {{ return t && t.type === "bar" && !hiddenSeries[i]; }})) {{
      if (minY > 0) minY = 0;
      if (maxY < 0) maxY = 0;
    }}
    if (minY === maxY) {{ minY -= 1; maxY += 1; }}
    var xMM = allX.length ? arrayMinMax(allX) : [0, Math.max(1, xCats.length - 1)];
    var minX = xMM[0], maxX = xMM[1];
    if (minX === maxX) {{ minX -= 1; maxX += 1; }}
    var sx = function(v) {{
      if (xIsCat) {{
        var ci = xCats.indexOf(String(v));
        if (ci < 0) return NaN;
        return padL + ((ci + 0.5) / Math.max(1, xCats.length)) * plotW;
      }}
      var n = Number(v);
      if (!isFinite(n)) return NaN;
      return padL + ((n - minX) / (maxX - minX)) * plotW;
    }};
    var sy = function(v) {{
      var n = Number(v);
      if (!isFinite(n)) return NaN;
      return padT + plotH - ((n - minY) / (maxY - minY)) * plotH;
    }};

    var svg = "";
    for (var g = 0; g <= 4; g++) {{
      var gy = padT + (g / 4) * plotH;
      var yv = maxY - (g / 4) * (maxY - minY);
      svg += '<line x1="' + padL + '" y1="' + gy + '" x2="' + (W - padR) + '" y2="' + gy + '" stroke="' + gridColor + '" />';
      svg += '<text x="' + (padL - 8) + '" y="' + (gy + 4) + '" text-anchor="end" font-size="10" fill="' + axisColor + '">' + esc(yv.toPrecision(3)) + '</text>';
    }}
    var xTicks = xIsCat ? xCats.slice(0, 12) : [0, 1, 2, 3, 4].map(function(i) {{ return minX + (i / 4) * (maxX - minX); }});
    xTicks.forEach(function(xt) {{
      var tx = sx(xt);
      if (!isFinite(tx)) return;
      var lbl = xIsCat ? String(xt).slice(0, 14) : Number(xt).toPrecision(3);
      svg += '<text x="' + tx + '" y="' + (H - 14) + '" text-anchor="middle" font-size="10" fill="' + axisColor + '">' + esc(lbl) + '</text>';
    }});

    var barTraces = traces.filter(function(t, i) {{ return t && t.type === "bar" && !hiddenSeries[i]; }});
    var barIdx = 0;
    traces.forEach(function(tr, idx) {{
      if (!tr || hiddenSeries[idx]) return;
      var col = esc(traceColor(tr, idx));
      var xs = Array.isArray(tr.x) ? tr.x : (Array.isArray(tr.y) ? tr.y.map(function(_, i) {{ return i; }}) : []);
      var ys = Array.isArray(tr.y) ? tr.y : [];
      var name = (typeof tr.name === "string" && tr.name) ? tr.name : ("Trace " + (idx + 1));
      if (tr.type === "bar") {{
        var groupW = Math.min(44, (plotW / Math.max(1, xs.length)) * 0.72);
        var bw = Math.max(4, groupW / Math.max(1, barTraces.length));
        var offset = (barIdx - (barTraces.length - 1) / 2) * bw;
        barIdx++;
        var baseY = sy(0);
        for (var i = 0; i < Math.min(xs.length, ys.length); i++) {{
          var cxBar = sx(xs[i]);
          var py = sy(ys[i]);
          if (!isFinite(cxBar) || !isFinite(py) || !isFinite(baseY)) continue;
          var px = cxBar + offset - bw / 2;
          var top = Math.min(py, baseY), bh = Math.max(1, Math.abs(baseY - py));
          svg += '<rect x="' + px.toFixed(1) + '" y="' + top.toFixed(1) + '" width="' + Math.max(1, bw - 1).toFixed(1) + '" height="' + bh.toFixed(1) + '" rx="2" fill="' + col + '" opacity="0.88" data-tip="' + esc(name + ': (' + xs[i] + ', ' + ys[i] + ')') + '"/>';
        }}
      }} else {{
        var pts = [];
        var mode = String(tr.mode || "lines+markers");
        for (var j = 0; j < Math.min(xs.length, ys.length); j++) {{
          var xj = sx(xs[j]), yj = sy(ys[j]);
          if (isFinite(xj) && isFinite(yj)) pts.push([xj, yj, xs[j], ys[j]]);
        }}
        if (mode.indexOf("lines") >= 0 && pts.length > 1) {{
          var d = pts.map(function(p, k) {{ return (k === 0 ? "M" : "L") + p[0].toFixed(1) + "," + p[1].toFixed(1); }}).join(" ");
          svg += '<path d="' + d + '" fill="none" stroke="' + col + '" stroke-width="2" />';
        }}
        if (mode.indexOf("markers") >= 0 || pts.length <= 20) {{
          pts.forEach(function(p) {{
            svg += '<circle cx="' + p[0].toFixed(1) + '" cy="' + p[1].toFixed(1) + '" r="3.5" fill="' + col + '" data-tip="' + esc(name + ': (' + p[2] + ', ' + p[3] + ')') + '"/>';
          }});
        }}
      }}
    }});

    root.innerHTML = (titleText ? '<div class="nb-chart-title">' + esc(titleText) + '</div>' : '') +
      '<svg class="nb-svg" viewBox="0 0 ' + W + ' ' + H + '">' + svg + '</svg>' + legendHtml;
    bindTips();
    bindLegend(plotSpec);
    reportHeight();
  }}

  function bindLegend(plotSpec) {{
    root.querySelectorAll("[data-series]").forEach(function(el) {{
      el.addEventListener("click", function() {{
        var i = el.getAttribute("data-series");
        hiddenSeries[i] = !hiddenSeries[i];
        renderOfflinePlotly(plotSpec);
      }});
    }});
  }}

  function vegaToPlotly(spec) {{
    var safeSpec = (spec && typeof spec === "object") ? spec : {{}};
    var rows = (safeSpec.data && Array.isArray(safeSpec.data.values)) ? safeSpec.data.values : [];
    var enc = (safeSpec.encoding && typeof safeSpec.encoding === "object") ? safeSpec.encoding : {{}};
    var xf = enc.x && enc.x.field, yf = enc.y && enc.y.field, cf = enc.color && enc.color.field;
    var mark = typeof safeSpec.mark === "string" ? safeSpec.mark : (safeSpec.mark && safeSpec.mark.type) || "point";
    var groups = Object.create(null);
    rows.forEach(function(r) {{
      if (!r || typeof r !== "object") return;
      var g = cf ? String(r[cf] != null ? r[cf] : "default") : "Series";
      if (!groups[g]) groups[g] = {{ x: [], y: [] }};
      groups[g].x.push(xf ? r[xf] : groups[g].x.length);
      groups[g].y.push(yf ? Number(r[yf]) : 0);
    }});
    var data = Object.keys(groups).map(function(name) {{
      return {{
        name: name,
        x: groups[name].x,
        y: groups[name].y,
        type: mark === "bar" ? "bar" : "scatter",
        mode: mark === "line" || mark === "area" ? "lines+markers" : "markers"
      }};
    }});
    return {{ data: data, layout: {{ title: safeSpec.title }} }};
  }}

  function bindTips() {{
    root.querySelectorAll("[data-tip]").forEach(function(el) {{
      el.addEventListener("mousemove", function(ev) {{ showTip(ev, el.getAttribute("data-tip")); }});
      el.addEventListener("mouseleave", hideTip);
    }});
  }}

  function renderSpec(spec, theme) {{
    lastSpec = spec;
    lastTheme = theme === "dark" ? "dark" : "light";
    document.body.className = lastTheme;
    hiddenSeries = {{}};
    renderedExternal = false;
    if (KIND === "plotly") {{
      if (ALLOW_EXT && window.Plotly && typeof window.Plotly.newPlot === "function") {{
        renderedExternal = true;
        root.innerHTML = '<div id="plot" style="width:100%;min-height:340px;"></div>';
        var lay = Object.assign({{ autosize: true, paper_bgcolor: "rgba(0,0,0,0)", plot_bgcolor: "rgba(0,0,0,0)", font: {{ color: lastTheme === "dark" ? "#e6edf3" : "#1f2328" }} }}, (spec && spec.layout) || {{}});
        window.Plotly.newPlot("plot", (spec && spec.data) || [], lay, {{ responsive: true, displaylogo: false }}).then(reportHeight, function() {{ renderedExternal = false; renderOfflinePlotly(spec); }});
        return;
      }}
      renderOfflinePlotly(spec);
    }} else {{
      if (ALLOW_EXT && typeof window.vegaEmbed === "function") {{
        renderedExternal = true;
        root.innerHTML = '<div id="vis" style="width:100%;"></div>';
        window.vegaEmbed("#vis", spec, {{ actions: false, theme: lastTheme === "dark" ? "dark" : undefined }}).then(reportHeight, function() {{ renderedExternal = false; renderOfflinePlotly(vegaToPlotly(spec)); }});
        return;
      }}
      renderOfflinePlotly(vegaToPlotly(spec));
    }}
  }}

  window.addEventListener("message", function(ev) {{
    if (ev.source !== window.parent) return;
    var d = ev && ev.data;
    if (!d || typeof d !== "object") return;
    if (d.type === "yi-nb-init" && typeof d.channelId === "string" && d.channelId) {{
      if (channelId && d.channelId !== channelId) return;
      channelId = d.channelId;
      post({{ type: "yi-nb-ready", channelId: channelId }});
      if (d.spec) renderSpec(d.spec, d.theme);
    }} else if (d.type === "yi-nb-render" && (!channelId || d.channelId === channelId)) {{
      if (d.channelId && !channelId) channelId = d.channelId;
      renderSpec(d.spec, d.theme);
    }}
  }});

  function announceReady() {{
    if (channelId) post({{ type: "yi-nb-ready", channelId: channelId }});
    if (ALLOW_EXT && lastSpec && !renderedExternal) {{
      if ((KIND === "plotly" && window.Plotly) || (KIND === "vega" && typeof window.vegaEmbed === "function")) {{
        renderSpec(lastSpec, lastTheme);
      }}
    }}
  }}

  var q = new URLSearchParams(window.location.search);
  channelId = q.get("ch") || "";
  if (ALLOW_EXT && document.readyState === "loading") {{
    document.addEventListener("DOMContentLoaded", announceReady, {{ once: true }});
    window.addEventListener("load", announceReady, {{ once: true }});
  }} else {{
    announceReady();
  }}
}})();
</script>
</body>
</html>"##
    );
    html.into_bytes()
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

    #[test]
    fn notebook_shell_routes_persist_outside_inline_lru() {
        let p = Previews::default();
        // Saturate the 64-slot inline LRU beyond capacity
        for i in 0..(MAX_INLINE_TOKENS + 8) {
            let _ = p.inline_token(&format!("<div>{i}</div>"), false, false).unwrap();
        }
        assert_eq!(
            p.resolve("_nb-shell/plotly.html?ch=abc").unwrap(),
            ResolvedTarget::NotebookShell {
                kind: NotebookShellKind::Plotly,
                allow_external: false,
            }
        );
        assert_eq!(
            p.resolve("_nb-shell/plotly-cdn.html").unwrap(),
            ResolvedTarget::NotebookShell {
                kind: NotebookShellKind::Plotly,
                allow_external: true,
            }
        );
        assert_eq!(
            p.resolve("_nb-shell/vega.html").unwrap(),
            ResolvedTarget::NotebookShell {
                kind: NotebookShellKind::Vega,
                allow_external: false,
            }
        );
        assert_eq!(
            p.resolve("_nb-shell/vega-cdn.html").unwrap(),
            ResolvedTarget::NotebookShell {
                kind: NotebookShellKind::Vega,
                allow_external: true,
            }
        );
        assert!(p.resolve("_nb-shell/unknown.html").is_err());

        let offline_html = String::from_utf8(render_notebook_shell(NotebookShellKind::Plotly, false)).unwrap();
        assert!(!offline_html.contains("cdn.plot.ly"));
        assert!(offline_html.contains("yi-nb-height"));
        assert!(offline_html.contains("ev.source !== window.parent"));
        assert!(offline_html.contains("function safeColor("));
        assert!(offline_html.contains("arrayMinMax"));

        let cdn_html = String::from_utf8(render_notebook_shell(NotebookShellKind::Plotly, true)).unwrap();
        assert!(cdn_html.contains("cdn.plot.ly/plotly-2.35.2.min.js"));
        assert!(cdn_html.contains("DOMContentLoaded"));

        let vega_offline = String::from_utf8(render_notebook_shell(NotebookShellKind::Vega, false)).unwrap();
        assert!(!vega_offline.contains("cdn.jsdelivr.net"));
        assert!(vega_offline.contains("var KIND = \"vega\""));
        assert!(vega_offline.contains("default-src 'none'"));
        assert!(
            vega_offline.contains("var groups = Object.create(null);"),
            "vegaToPlotly must use null-prototype map so keys like constructor never throw"
        );

        let vega_cdn = String::from_utf8(render_notebook_shell(NotebookShellKind::Vega, true)).unwrap();
        assert!(vega_cdn.contains("vega@5.30.0"));
        assert!(vega_cdn.contains("vega-lite@5.21.0"));
        assert!(vega_cdn.contains("vega-embed@6.26.0"));
        assert!(vega_cdn.contains("https:"));
    }

    #[test]
    fn notebook_shell_cdn_csp_pins_script_origin_and_blocks_exfiltration() {
        // Offline shells remain identical to the standard offline sandbox CSP.
        for kind in [NotebookShellKind::Plotly, NotebookShellKind::Vega] {
            assert_eq!(notebook_shell_meta_csp(kind, false), sandbox_meta_csp(false, false));
            assert_eq!(notebook_shell_header_csp(kind, false), sandbox_header_csp(false, false));
        }

        // Plotly CDN shell pins script-src strictly to https://cdn.plot.ly and keeps connect/img/style/media/font offline.
        let plotly_meta = notebook_shell_meta_csp(NotebookShellKind::Plotly, true);
        let plotly_hdr = notebook_shell_header_csp(NotebookShellKind::Plotly, true);
        assert!(!plotly_meta.contains("sandbox allow-scripts"));
        assert!(plotly_hdr.starts_with("sandbox allow-scripts; "));
        for csp in [plotly_meta, plotly_hdr] {
            assert!(csp.contains("script-src 'unsafe-inline' 'unsafe-eval' blob: data: https://cdn.plot.ly;"));
            assert!(!csp.contains("https://cdn.jsdelivr.net"));
            assert!(!csp.contains("https:;"), "wildcard https: must not appear in {csp}");
            assert!(!csp.ends_with("https:"), "trailing wildcard https: must not appear in {csp}");
            assert!(csp.contains("style-src 'unsafe-inline' blob: data:;"));
            assert!(csp.contains("img-src data: blob:;"));
            assert!(csp.contains("media-src data: blob:;"));
            assert!(csp.contains("font-src data: blob:;"));
            assert!(csp.contains("connect-src data: blob:"));
            assert!(!csp.contains("connect-src data: blob: https:"));
            assert!(!csp.contains("img-src data: blob: https:"));
        }
        let plotly_html = String::from_utf8(render_notebook_shell(NotebookShellKind::Plotly, true)).unwrap();
        assert!(plotly_html.contains(&format!("content=\"{plotly_meta}\"")));
        assert!(plotly_html.contains(
            r#"src="https://cdn.plot.ly/plotly-2.35.2.min.js" crossorigin="anonymous" referrerpolicy="no-referrer""#
        ));

        // Vega CDN shell pins script-src strictly to https://cdn.jsdelivr.net and keeps connect/img/style/media/font offline.
        let vega_meta = notebook_shell_meta_csp(NotebookShellKind::Vega, true);
        let vega_hdr = notebook_shell_header_csp(NotebookShellKind::Vega, true);
        assert!(!vega_meta.contains("sandbox allow-scripts"));
        assert!(vega_hdr.starts_with("sandbox allow-scripts; "));
        for csp in [vega_meta, vega_hdr] {
            assert!(csp.contains("script-src 'unsafe-inline' 'unsafe-eval' blob: data: https://cdn.jsdelivr.net;"));
            assert!(!csp.contains("https://cdn.plot.ly"));
            assert!(!csp.contains("https:;"), "wildcard https: must not appear in {csp}");
            assert!(!csp.ends_with("https:"), "trailing wildcard https: must not appear in {csp}");
            assert!(csp.contains("style-src 'unsafe-inline' blob: data:;"));
            assert!(csp.contains("img-src data: blob:;"));
            assert!(csp.contains("media-src data: blob:;"));
            assert!(csp.contains("font-src data: blob:;"));
            assert!(csp.contains("connect-src data: blob:"));
            assert!(!csp.contains("connect-src data: blob: https:"));
            assert!(!csp.contains("img-src data: blob: https:"));
        }
        let vega_html = String::from_utf8(render_notebook_shell(NotebookShellKind::Vega, true)).unwrap();
        assert!(vega_html.contains(&format!("content=\"{vega_meta}\"")));
        assert_eq!(
            vega_html.matches(r#"crossorigin="anonymous" referrerpolicy="no-referrer""#).count(),
            3
        );
    }

    #[test]
    fn pdf_shell_route_persists_with_strict_null_origin_offline_csp() {
        let p = Previews::default();
        for i in 0..(MAX_INLINE_TOKENS + 6) {
            let _ = p.inline_token(&format!("<div>{i}</div>"), false, false).unwrap();
        }
        assert_eq!(
            p.resolve("_pdf-shell/viewer.html?ch=pdf-1").unwrap(),
            ResolvedTarget::PdfShell
        );
        assert!(p.resolve("_pdf-shell/unknown.html").is_err());

        let meta = crate::pdf_shell::pdf_shell_meta_csp();
        let hdr = crate::pdf_shell::pdf_shell_header_csp();
        assert!(!meta.contains("sandbox"));
        assert!(hdr.starts_with("sandbox allow-scripts; "));
        for csp in [meta, hdr] {
            assert!(!csp.contains("'self'"), "opaque null-origin sandbox must never rely on 'self': {csp}");
            assert!(!csp.contains("allow-same-origin"), "PDF sandbox must never grant allow-same-origin: {csp}");
            assert!(!csp.contains("https:"), "PDF sandbox must be 100% offline: {csp}");
            assert!(!csp.contains("'unsafe-eval'"), "PDF sandbox must not permit unsafe-eval: {csp}");
            assert!(csp.contains("script-src 'unsafe-inline' blob:;"));
            assert!(csp.contains("worker-src blob:;"));
            assert!(csp.contains("connect-src blob: data:"));
            assert!(csp.contains("object-src 'none'"));
            assert!(csp.contains("base-uri 'none'"));
            assert!(csp.contains("form-action 'none'"));
        }

        let html = String::from_utf8(crate::pdf_shell::render_pdf_shell()).unwrap();
        assert!(html.contains(&format!("content=\"{meta}\"")));
        assert!(html.contains("ev.source !== window.parent"));
        assert!(html.contains("isEvalSupported: false"));
        assert!(html.contains("useWorkerFetch: false"));
        assert!(html.contains("PDFWorker({ port: activeRawWorker })"));
        assert!(html.contains("BridgeCMapReaderFactory"));
        assert!(html.contains("BridgeStandardFontDataFactory"));
        assert!(html.contains("BridgeRangeTransport"));
    }
}
