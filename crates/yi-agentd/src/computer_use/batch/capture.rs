//! UIA-first desktop observation, <=640px JPEG re-encoding, multi-DPI coordinate mapping,
//! element tree diffing, and compact prompt context formatting.

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use image::imageops::FilterType;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use yi_proto::AppError;

/// Default maximum image width/height for compact chat-mode screenshots.
pub const DEFAULT_MAX_IMAGE_DIM: u32 = 640;
/// Default JPEG quality (balances crisp UI text with 20-45 KB wire size).
pub const DEFAULT_JPEG_QUALITY: u8 = 70;
/// Cap on interactive UIA elements returned per observation.
pub const MAX_UIA_ELEMENTS: usize = 80;

/// Screen rectangle in virtual desktop coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Linear mapping between the compressed image sent to the model and virtual desktop coordinates.
///
/// Supports negative virtual-desktop origins (secondary monitors placed left/above the primary display)
/// and per-monitor DPI scaling (`1.0`, `1.25`, `1.5`, `2.0`).
#[derive(Debug, Clone, PartialEq)]
pub struct FrameTransform {
    pub origin_x: f64,
    pub origin_y: f64,
    pub logical_width: f64,
    pub logical_height: f64,
    /// Original screenshot pixel dimensions reported by the native driver for `capture_id`.
    pub raw_width: u32,
    pub raw_height: u32,
    /// Compressed JPEG pixel dimensions sent to the model.
    pub image_width: u32,
    pub image_height: u32,
    pub dpi_scale: f64,
}

impl FrameTransform {
    pub fn new(
        origin_x: f64,
        origin_y: f64,
        logical_width: f64,
        logical_height: f64,
        image_width: u32,
        image_height: u32,
        dpi_scale: f64,
    ) -> Self {
        let iw = image_width.max(1);
        let ih = image_height.max(1);
        Self {
            origin_x,
            origin_y,
            logical_width: logical_width.max(1.0),
            logical_height: logical_height.max(1.0),
            raw_width: iw,
            raw_height: ih,
            image_width: iw,
            image_height: ih,
            dpi_scale: if dpi_scale.is_finite() && dpi_scale > 0.0 {
                dpi_scale
            } else {
                1.0
            },
        }
    }

    /// Record the native driver's original screenshot dimensions prior to in-memory downscaling.
    pub fn with_raw_size(mut self, raw_width: u32, raw_height: u32) -> Self {
        self.raw_width = raw_width.max(1);
        self.raw_height = raw_height.max(1);
        self
    }

    /// Map compressed model image coordinates `[0..image_width, 0..image_height]` into virtual
    /// desktop OS coordinates (for `SafetyGate::point_hits_protected` and `move_cursor(desktop)`).
    pub fn image_to_screen(&self, ix: f64, iy: f64) -> (f64, f64) {
        let clamped_x = ix.clamp(0.0, self.image_width as f64);
        let clamped_y = iy.clamp(0.0, self.image_height as f64);
        let sx = self.origin_x + (clamped_x / self.image_width as f64) * self.logical_width;
        let sy = self.origin_y + (clamped_y / self.image_height as f64) * self.logical_height;
        (sx, sy)
    }

    /// Map compressed model image coordinates into the native driver's `capture_id`-relative pixel
    /// coordinates `[0..raw_width, 0..raw_height]`, without adding window origin or desktop scaling.
    pub fn image_to_capture(&self, ix: f64, iy: f64) -> (f64, f64) {
        let clamped_x = ix.clamp(0.0, self.image_width as f64);
        let clamped_y = iy.clamp(0.0, self.image_height as f64);
        let cx = (clamped_x / self.image_width as f64) * self.raw_width as f64;
        let cy = (clamped_y / self.image_height as f64) * self.raw_height as f64;
        (cx, cy)
    }

    /// Map desktop coordinates back into image coordinates.
    #[cfg(test)]
    pub fn screen_to_image(&self, sx: f64, sy: f64) -> (f64, f64) {
        let ix = ((sx - self.origin_x) / self.logical_width) * self.image_width as f64;
        let iy = ((sy - self.origin_y) / self.logical_height) * self.image_height as f64;
        (ix, iy)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSummary {
    pub window_id: u64,
    pub pid: u64,
    pub title: String,
    pub process_name: String,
    pub is_foreground: bool,
    pub rect: Option<BatchRect>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementEntry {
    pub alias: String,
    pub token: String,
    pub window_id: u64,
    pub pid: u64,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub enabled: Option<bool>,
    pub rect: Option<BatchRect>,
}

#[derive(Debug, Clone, Default)]
pub struct ScreenSnapshot {
    pub windows: Vec<WindowSummary>,
    pub active_window: Option<WindowSummary>,
    pub elements: Vec<ElementEntry>,
    pub uia_tree_excerpt: Option<String>,
    pub capture_id: Option<String>,
    /// True when `capture_id` / `frame` / JPEG came from `get_desktop_state` (full desktop)
    /// rather than `get_window_state`, so coordinate actions must omit window `pid`/`window_id`.
    pub capture_is_desktop: bool,
    pub frame: Option<FrameTransform>,
    pub jpeg_bytes: Option<Vec<u8>>,
    pub jpeg_b64: Option<String>,
    pub image_width: u32,
    pub image_height: u32,
}

impl ScreenSnapshot {
    pub fn find_element(&self, alias: &str) -> Option<&ElementEntry> {
        let want = alias.trim();
        self.elements
            .iter()
            .find(|e| e.alias.eq_ignore_ascii_case(want) || e.token == want)
    }

    pub fn find_window_by_query(&self, query: &str) -> Option<&WindowSummary> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return None;
        }
        self.windows
            .iter()
            .find(|w| w.title.to_ascii_lowercase() == q)
            .or_else(|| {
                self.windows.iter().find(|w| {
                    w.title.to_ascii_lowercase().contains(&q)
                        || w.process_name.to_ascii_lowercase().contains(&q)
                })
            })
    }
}

/// Compact diff of interactive UIA elements between pre-batch and post-batch observations.
#[derive(Debug, Clone, Default)]
pub struct ElementDiff {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed_count: usize,
}

impl ElementDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed_count == 0
    }
}

fn elem_key(e: &ElementEntry) -> (String, String) {
    (e.role.to_ascii_lowercase(), e.name.to_ascii_lowercase())
}

/// Compare interactive element lists before and after a batch to highlight newly enabled/changed controls.
/// Uses per-`(role, name)` FIFO queues so multiple unnamed/same-named controls pair cleanly in order.
pub fn diff_elements(before: &[ElementEntry], after: &[ElementEntry]) -> ElementDiff {
    let mut prev_map: HashMap<(String, String), VecDeque<&ElementEntry>> = HashMap::new();
    for e in before {
        prev_map.entry(elem_key(e)).or_default().push_back(e);
    }
    let mut diff = ElementDiff::default();

    for e in after {
        let k = elem_key(e);
        match prev_map.get_mut(&k).and_then(VecDeque::pop_front) {
            None => {
                diff.added.push(format_element_line(e));
            }
            Some(old) => {
                let mut notes = Vec::new();
                if old.enabled != e.enabled {
                    match e.enabled {
                        Some(true) => notes.push("now enabled".to_string()),
                        Some(false) => notes.push("now disabled".to_string()),
                        None => {}
                    }
                }
                if old.value != e.value {
                    let nv = e.value.as_deref().unwrap_or("");
                    notes.push(format!("val=\"{}\"", sanitize_untrusted_text(nv, 64)));
                }
                if !notes.is_empty() {
                    diff.changed.push(format!(
                        "{} [{}] name=\"{}\" ({})",
                        e.alias,
                        sanitize_untrusted_text(&e.role, 32),
                        sanitize_untrusted_text(&e.name, 80),
                        notes.join(", ")
                    ));
                }
            }
        }
    }
    diff.removed_count = prev_map.values().map(VecDeque::len).sum();
    diff
}

/// Re-encode arbitrary PNG/JPEG/WebP screenshot bytes into a compact `<=max_dim` JPEG in memory,
/// returning `(jpeg_bytes, out_w, out_h, raw_w, raw_h)`.
pub fn compress_image_to_jpeg_with_source(
    raw_bytes: &[u8],
    max_dim: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32, u32, u32)> {
    let img = image::load_from_memory(raw_bytes)
        .map_err(|e| anyhow!("failed to decode screenshot: {e}"))?;
    let (raw_w, raw_h) = (img.width(), img.height());
    let resized = if max_dim > 0 && (raw_w > max_dim || raw_h > max_dim) {
        img.resize(max_dim, max_dim, FilterType::Triangle)
    } else {
        img
    };
    let out_w = resized.width();
    let out_h = resized.height();
    let rgb = resized.to_rgb8();
    let mut buf = Vec::with_capacity(24 * 1024);
    let mut enc =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(35, 95));
    enc.encode_image(&rgb)
        .map_err(|e| anyhow!("failed to encode JPEG screenshot: {e}"))?;
    Ok((buf, out_w, out_h, raw_w, raw_h))
}

/// Re-encode arbitrary PNG/JPEG/WebP screenshot bytes into a compact `<=max_dim` JPEG in memory.
#[cfg(test)]
pub fn compress_image_to_jpeg(
    raw_bytes: &[u8],
    max_dim: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32)> {
    let (buf, out_w, out_h, _, _) = compress_image_to_jpeg_with_source(raw_bytes, max_dim, quality)?;
    Ok((buf, out_w, out_h))
}

/// Escape closing tag sequences inside untrusted screen strings so screen text cannot break out
/// of `<untrusted-screen-data>...</untrusted-screen-data>`.
pub fn sanitize_untrusted_text(raw: &str, max_chars: usize) -> String {
    let single_line: String = raw
        .chars()
        .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
        .take(max_chars)
        .collect();
    single_line
        .replace("</untrusted-screen-data>", "[/untrusted-screen-data]")
        .replace("<untrusted-screen-data>", "[untrusted-screen-data]")
        .replace("</yi-desktop-context>", "[/yi-desktop-context]")
        .replace("<yi-desktop-context>", "[yi-desktop-context]")
}

pub fn format_element_line(el: &ElementEntry) -> String {
    let mut line = format!(
        "{} [{}] name=\"{}\"",
        el.alias,
        sanitize_untrusted_text(&el.role, 32),
        sanitize_untrusted_text(&el.name, 96)
    );
    if let Some(val) = el.value.as_deref().filter(|v| !v.is_empty()) {
        line.push_str(&format!(" val=\"{}\"", sanitize_untrusted_text(val, 64)));
    }
    if el.enabled == Some(false) {
        line.push_str(" disabled");
    }
    if let Some(r) = &el.rect {
        line.push_str(&format!(" rect=({},{},{},{})", r.x, r.y, r.width, r.height));
    }
    line
}

fn is_noise_window(w: &WindowSummary, query_matched: bool) -> bool {
    let t = w.title.trim();
    if t.is_empty()
        || t.starts_with("Cua.AgentCursorOverlay")
        || matches!(t, "Program Manager" | "Default IME" | "MSCTFIME UI")
    {
        return true;
    }
    if !w.is_foreground && !query_matched {
        if let Some(ref r) = w.rect {
            // Windows represents minimized top-level windows as tiny ~160x28 titlebar stubs.
            if r.width <= 180 && r.height <= 40 {
                return true;
            }
        }
    }
    false
}

fn window_query_score(w: &WindowSummary, query_lower: &str, tokens: &[&str]) -> u32 {
    if query_lower.is_empty() {
        return 0;
    }
    let title = w.title.to_ascii_lowercase();
    if title.len() >= 3 && query_lower.contains(&title) {
        return 100;
    }
    let mut hits = 0u32;
    for tok in tokens {
        if title.contains(tok) {
            hits += 1;
        }
    }
    hits
}

/// Format a compact window-list digest for `<yi-desktop-context>` turn pre-injection.
pub fn format_windows_digest(windows: &[WindowSummary], protected_pids: &HashSet<u32>) -> String {
    format_windows_digest_for_query(windows, protected_pids, None)
}

/// Format a compact window-list digest, prioritizing foreground and windows matching `query_hint`.
pub fn format_windows_digest_for_query(
    windows: &[WindowSummary],
    protected_pids: &HashSet<u32>,
    query_hint: Option<&str>,
) -> String {
    let mut out = String::new();
    let query_lower = query_hint.unwrap_or("").to_ascii_lowercase();
    let tokens: Vec<&str> = query_lower
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| t.len() >= 3 && !matches!(*t, "the" | "and" | "for" | "with" | "from" | "open" | "window" | "form" | "desktop" | "click" | "set"))
        .collect();

    let mut ranked: Vec<(u32, usize, &WindowSummary)> = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| !protected_pids.contains(&(w.pid as u32)))
        .filter_map(|(idx, w)| {
            let score = window_query_score(w, &query_lower, &tokens);
            if is_noise_window(w, score > 0) {
                return None;
            }
            Some((score, idx, w))
        })
        .collect();

    // Sort query-matched windows first, then foreground, then original Z-order.
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.2.is_foreground.cmp(&a.2.is_foreground))
            .then_with(|| a.1.cmp(&b.1))
    });
    let visible: Vec<&WindowSummary> = ranked.into_iter().take(24).map(|(_, _, w)| w).collect();
    if visible.is_empty() {
        return out;
    }
    if let Some(fg) = visible.iter().find(|w| w.is_foreground) {
        out.push_str(&format!(
            "Foreground: wid={} pid={} title=\"{}\"\n",
            fg.window_id,
            fg.pid,
            sanitize_untrusted_text(&fg.title, 96)
        ));
    }
    out.push_str("Open windows:\n");
    for w in visible {
        let size = w
            .rect
            .as_ref()
            .map(|r| format!(" {}x{}", r.width, r.height))
            .unwrap_or_default();
        out.push_str(&format!(
            "- wid={} pid={}{} title=\"{}\"\n",
            w.window_id,
            w.pid,
            size,
            sanitize_untrusted_text(&w.title, 88)
        ));
    }
    out
}

/// Render a compact text summary of a captured `ScreenSnapshot` (with optional UIA diff).
pub fn format_snapshot_text(snap: &ScreenSnapshot, diff: Option<&ElementDiff>) -> String {
    let mut out = String::with_capacity(1536);
    if let Some(ref f) = snap.frame {
        out.push_str(&format!(
            "IMAGE: {}x{} (screen origin=({:.0},{:.0}) size={:.0}x{:.0} dpi={:.2})\n",
            f.image_width,
            f.image_height,
            f.origin_x,
            f.origin_y,
            f.logical_width,
            f.logical_height,
            f.dpi_scale
        ));
    }
    out.push_str("<untrusted-screen-data>\n");
    if let Some(ref w) = snap.active_window {
        out.push_str(&format!(
            "WINDOW: wid={} pid={} title=\"{}\" proc=\"{}\"\n",
            w.window_id,
            w.pid,
            sanitize_untrusted_text(&w.title, 120),
            sanitize_untrusted_text(&w.process_name, 48),
        ));
    }
    if let Some(d) = diff.filter(|d| !d.is_empty()) {
        out.push_str("CHANGES:\n");
        for line in &d.added {
            out.push_str("+ ");
            out.push_str(line);
            out.push('\n');
        }
        for line in &d.changed {
            out.push_str("~ ");
            out.push_str(line);
            out.push('\n');
        }
        if d.removed_count > 0 {
            out.push_str(&format!("- {} element(s) removed\n", d.removed_count));
        }
    }
    if !snap.elements.is_empty() {
        out.push_str("ELEMENTS:\n");
        for el in &snap.elements {
            out.push_str(&format_element_line(el));
            out.push('\n');
        }
    }
    if let Some(ref tree) = snap.uia_tree_excerpt {
        if !tree.is_empty() {
            out.push_str("UIA_TREE:\n");
            out.push_str(tree);
            out.push('\n');
        }
    }
    out.push_str("</untrusted-screen-data>");
    out
}

pub fn parse_rect(v: &Value) -> Option<BatchRect> {
    let obj = v
        .get("rect")
        .or_else(|| v.get("bounds"))
        .or_else(|| v.get("frame"))
        .unwrap_or(v);
    let x = obj.get("x").or_else(|| obj.get("left")).and_then(Value::as_f64)?;
    let y = obj.get("y").or_else(|| obj.get("top")).and_then(Value::as_f64)?;
    let w = obj
        .get("width")
        .or_else(|| obj.get("w"))
        .and_then(Value::as_f64)
        .or_else(|| obj.get("right").and_then(Value::as_f64).map(|r| r - x))?;
    let h = obj
        .get("height")
        .or_else(|| obj.get("h"))
        .and_then(Value::as_f64)
        .or_else(|| obj.get("bottom").and_then(Value::as_f64).map(|b| b - y))?;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(BatchRect {
        x: x.round() as i32,
        y: y.round() as i32,
        width: w.round().max(1.0) as u32,
        height: h.round().max(1.0) as u32,
    })
}

pub fn parse_windows(data: &Value) -> Vec<WindowSummary> {
    let mut out = Vec::new();
    let arr = data
        .get("windows")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    for item in arr.into_iter().flatten() {
        let Some(wid) = item
            .get("window_id")
            .or_else(|| item.get("windowId"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_u64)
        else {
            continue;
        };
        let pid = item.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let process_name = item
            .get("process_name")
            .or_else(|| item.get("app_name"))
            .or_else(|| item.get("owner_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let is_foreground = item
            .get("is_foreground")
            .or_else(|| item.get("is_active"))
            .or_else(|| item.get("focused"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rect = parse_rect(item);
        if wid > 0 && !title.trim().is_empty() {
            out.push(WindowSummary {
                window_id: wid,
                pid,
                title,
                process_name,
                is_foreground,
                rect,
            });
        }
    }
    out
}

pub fn extract_first_image_bytes(response: &Value) -> Option<Vec<u8>> {
    for item in response["content"].as_array().into_iter().flatten() {
        if item["type"] == "image" {
            if let Some(b64) = item["data"].as_str() {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

fn response_error_text(resp: &Value) -> String {
    for item in resp["content"].as_array().into_iter().flatten() {
        if let Some(t) = item["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return t.chars().take(240).collect();
        }
    }
    "desktop driver returned an error".into()
}

/// Resolve the target window from `windows`, rejecting protected windows and failing explicitly
/// instead of silently falling back when the caller specified an explicit window selector.
pub(crate) fn select_target_window(
    windows: &[WindowSummary],
    preferred_window_id: Option<u64>,
    preferred_pid: Option<u64>,
    preferred_title: Option<&str>,
    protected_pids: &HashSet<u32>,
) -> Result<Option<WindowSummary>> {
    let title_q = preferred_title
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty());
    let explicit = preferred_window_id.is_some() || preferred_pid.is_some() || title_q.is_some();

    let protected_err = || {
        AppError::forbidden(
            "computerUse.protectedTarget",
            "Target window belongs to Yi Console and is protected from automation",
        )
        .into()
    };

    if let Some(wid) = preferred_window_id {
        if let Some(w) = windows.iter().find(|w| w.window_id == wid) {
            if protected_pids.contains(&(w.pid as u32)) {
                return Err(protected_err());
            }
            return Ok(Some(w.clone()));
        }
        bail!("Target window wid={wid} was not found (it may have closed); refresh open windows");
    }

    if let Some(ref q) = title_q {
        let mut saw_protected = false;
        if let Some(w) = windows.iter().find(|w| w.title.to_ascii_lowercase() == *q) {
            if protected_pids.contains(&(w.pid as u32)) {
                saw_protected = true;
            } else {
                return Ok(Some(w.clone()));
            }
        }
        for w in windows {
            if w.title.to_ascii_lowercase().contains(q)
                || w.process_name.to_ascii_lowercase().contains(q)
            {
                if protected_pids.contains(&(w.pid as u32)) {
                    saw_protected = true;
                } else {
                    return Ok(Some(w.clone()));
                }
            }
        }
        if saw_protected {
            return Err(protected_err());
        }
        bail!("No open window matching title `{q}` was found");
    }

    if let Some(pid) = preferred_pid {
        if protected_pids.contains(&(pid as u32)) {
            return Err(protected_err());
        }
        if let Some(w) = windows.iter().find(|w| w.pid == pid) {
            return Ok(Some(w.clone()));
        }
        bail!("No open window with pid={pid} was found");
    }

    debug_assert!(!explicit);
    let fallback = windows
        .iter()
        .find(|w| w.is_foreground && !protected_pids.contains(&(w.pid as u32)))
        .or_else(|| {
            windows
                .iter()
                .find(|w| !protected_pids.contains(&(w.pid as u32)))
        })
        .cloned();
    Ok(fallback)
}

/// Decide whether `capture_snapshot` should select and inspect a target window, or skip straight
/// to `get_desktop_state` when a pure full-desktop capture was requested with no window selector.
pub(crate) fn resolve_capture_target_window(
    windows: &[WindowSummary],
    preferred_window_id: Option<u64>,
    preferred_pid: Option<u64>,
    preferred_title: Option<&str>,
    force_desktop_image: bool,
    protected_pids: &HashSet<u32>,
) -> Result<Option<WindowSummary>> {
    let has_explicit_selector = preferred_window_id.is_some()
        || preferred_pid.is_some()
        || preferred_title.is_some_and(|t| !t.trim().is_empty());
    if force_desktop_image && !has_explicit_selector {
        return Ok(None);
    }
    select_target_window(
        windows,
        preferred_window_id,
        preferred_pid,
        preferred_title,
        protected_pids,
    )
}

/// Capture UIA-first observation through `Desktop::execute_direct`, optionally attaching a
/// compact `<=max_dim` JPEG encoded in memory with exact `FrameTransform`.
#[allow(clippy::too_many_arguments)]
pub async fn capture_snapshot(
    hub: &crate::hub::Hub,
    sid: &str,
    ticket: &str,
    preferred_window_id: Option<u64>,
    preferred_pid: Option<u64>,
    preferred_title: Option<&str>,
    include_image: bool,
    force_desktop_image: bool,
    max_image_dim: u32,
    protected_pids: &HashSet<u32>,
) -> Result<ScreenSnapshot> {
    let mut snap = ScreenSnapshot::default();
    let list_resp = hub
        .desktop
        .execute_direct(hub, sid, ticket, "list_windows", serde_json::Map::new())
        .await?;
    if list_resp["isError"] == true {
        bail!("list_windows failed: {}", response_error_text(&list_resp));
    }
    let list_data = crate::computer_use::extract_structured(&list_resp);
    let windows = parse_windows(&list_data);
    hub.desktop.update_window_cache(windows.clone());

    let target = resolve_capture_target_window(
        &windows,
        preferred_window_id,
        preferred_pid,
        preferred_title,
        force_desktop_image,
        protected_pids,
    )?;
    snap.windows = windows;
    snap.active_window = target.clone();
    let eff_dim = max_image_dim.clamp(256, 1600);

    if let Some(ref win) = target {
        let mut args = serde_json::Map::new();
        args.insert("pid".into(), json!(win.pid));
        args.insert("window_id".into(), json!(win.window_id));
        args.insert("include_screenshot".into(), json!(include_image && !force_desktop_image));
        args.insert("include_accessibility_tree".into(), json!(true));
        if include_image && !force_desktop_image {
            args.insert("max_image_dimension".into(), json!(eff_dim));
        }
        let ws_resp = hub
            .desktop
            .execute_direct(hub, sid, ticket, "get_window_state", args)
            .await?;
        if ws_resp["isError"] == true {
            bail!(
                "get_window_state failed for wid={}: {}",
                win.window_id,
                response_error_text(&ws_resp)
            );
        }
        let ws_data = crate::computer_use::extract_structured(&ws_resp);
        if let Some(cid) = ws_data["capture_id"].as_str() {
            snap.capture_id = Some(cid.to_string());
        }
        if let Some(arr) = ws_data["elements"].as_array() {
            for (idx, el) in arr.iter().take(MAX_UIA_ELEMENTS).enumerate() {
                let Some(token) = el["element_token"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let role = el
                    .get("role")
                    .or_else(|| el.get("control_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("control")
                    .to_string();
                let name = el
                    .get("name")
                    .or_else(|| el.get("title"))
                    .or_else(|| el.get("label"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let value = el.get("value").and_then(Value::as_str).map(str::to_string);
                let enabled = el
                    .get("enabled")
                    .or_else(|| el.get("is_enabled"))
                    .and_then(Value::as_bool);
                let rect = parse_rect(el);
                snap.elements.push(ElementEntry {
                    alias: format!("#e{}", idx + 1),
                    token: token.to_string(),
                    window_id: win.window_id,
                    pid: win.pid,
                    role,
                    name,
                    value,
                    enabled,
                    rect,
                });
            }
        }
        if let Some(text) = ws_resp["content"]
            .as_array()
            .and_then(|arr| arr.iter().find(|c| c["type"] == "text"))
            .and_then(|c| c["text"].as_str())
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('{') {
                let safe_lines: Vec<String> = trimmed
                    .lines()
                    .filter(|l| {
                        !l.contains("TitleBar")
                            && !l.contains("MenuBar")
                            && !l.contains("Minimize")
                            && !l.contains("Maximize")
                            && !l.contains("Close")
                    })
                    .take(50)
                    .map(|l| sanitize_untrusted_text(l, 160))
                    .collect();
                if !safe_lines.is_empty() {
                    snap.uia_tree_excerpt = Some(safe_lines.join("\n"));
                }
            }
        }
        if include_image && !force_desktop_image {
            if let Some(raw) = extract_first_image_bytes(&ws_resp) {
                if let Ok((jpeg, iw, ih, raw_w, raw_h)) =
                    compress_image_to_jpeg_with_source(&raw, eff_dim, DEFAULT_JPEG_QUALITY)
                {
                    let r = parse_rect(&ws_data).or_else(|| win.rect.clone());
                    let (ox, oy, lw, lh) = r
                        .map(|r| (r.x as f64, r.y as f64, r.width as f64, r.height as f64))
                        .unwrap_or((0.0, 0.0, iw as f64, ih as f64));
                    let dpi = ws_data["dpi_scale"]
                        .as_f64()
                        .or_else(|| ws_data["scale_factor"].as_f64())
                        .unwrap_or(1.0);
                    snap.frame = Some(
                        FrameTransform::new(ox, oy, lw, lh, iw, ih, dpi)
                            .with_raw_size(raw_w, raw_h),
                    );
                    snap.image_width = iw;
                    snap.image_height = ih;
                    snap.jpeg_b64 = Some(base64::engine::general_purpose::STANDARD.encode(&jpeg));
                    snap.jpeg_bytes = Some(jpeg);
                }
            }
        }
    }

    if (include_image && snap.jpeg_b64.is_none()) || force_desktop_image {
        let mut args = serde_json::Map::new();
        args.insert("max_image_dimension".into(), json!(eff_dim));
        let ds_resp = hub
            .desktop
            .execute_direct(hub, sid, ticket, "get_desktop_state", args)
            .await?;
        if ds_resp["isError"] == true {
            bail!("get_desktop_state failed: {}", response_error_text(&ds_resp));
        }
        let ds_data = crate::computer_use::extract_structured(&ds_resp);
        snap.capture_is_desktop = true;
        snap.capture_id = ds_data["capture_id"].as_str().map(str::to_string);
        if let Some(raw) = extract_first_image_bytes(&ds_resp) {
            if let Ok((jpeg, iw, ih, raw_w, raw_h)) =
                compress_image_to_jpeg_with_source(&raw, eff_dim, DEFAULT_JPEG_QUALITY)
            {
                let ox = ds_data["origin_x"]
                    .as_f64()
                    .or_else(|| ds_data["x"].as_f64())
                    .unwrap_or(0.0);
                let oy = ds_data["origin_y"]
                    .as_f64()
                    .or_else(|| ds_data["y"].as_f64())
                    .unwrap_or(0.0);
                let lw = ds_data["screen_width"]
                    .as_f64()
                    .or_else(|| ds_data["width"].as_f64())
                    .unwrap_or(iw as f64);
                let lh = ds_data["screen_height"]
                    .as_f64()
                    .or_else(|| ds_data["height"].as_f64())
                    .unwrap_or(ih as f64);
                let dpi = ds_data["dpi_scale"]
                    .as_f64()
                    .or_else(|| ds_data["scale_factor"].as_f64())
                    .unwrap_or(1.0);
                snap.frame = Some(
                    FrameTransform::new(ox, oy, lw, lh, iw, ih, dpi).with_raw_size(raw_w, raw_h),
                );
                snap.image_width = iw;
                snap.image_height = ih;
                snap.jpeg_b64 = Some(base64::engine::general_purpose::STANDARD.encode(&jpeg));
                snap.jpeg_bytes = Some(jpeg);
            }
        }
    }

    Ok(snap)
}
