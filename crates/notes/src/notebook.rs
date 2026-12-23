//! Jupyter `.ipynb` notebook indexing, large-output detachment (`__yiOutputRef`),
//! lossless original-disk rehydration, history output stripping, structured nbformat 4.5 building,
//! Markdown export, and slim AI MCP inspection.

use crate::markdown::{
    apply_properties, count_checks, make_etag, make_excerpt, normalize_priority, normalize_status,
    parse_inline_tags, parse_outline, parse_wikilinks, prop_bool, prop_string, prop_tags,
    sha256_hex, validate_property_keys,
};
use crate::types::{NoteMeta, OutlinkRef, OutlineHeading, VaultConfig};
use crate::vault::{
    detect_image_mime, meta_mtime_ms, nfc_lower, save_image_asset, IndexedNote,
};
use anyhow::{bail, Result};
use base64::Engine as _;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::time::UNIX_EPOCH;
use yi_proto::{error_codes, AppError};

pub const MAX_NOTEBOOK_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_NOTEBOOK_INDEX_BYTES: usize = 64 * 1024;
pub const INLINE_OUTPUT_THRESHOLD: usize = 128 * 1024;
pub const MAX_SINGLE_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
pub const HISTORY_STRIP_OUTPUT_BYTES: usize = 32 * 1024;
pub const MAX_NOTEBOOK_HISTORY_PER_FILE: usize = 20;

const MAX_CELL_OUTPUT_INDEX_BYTES: usize = 2 * 1024;
const MAX_MCP_TEXT_OUTPUT_BYTES: usize = 4 * 1024;
const MAX_MCP_RICH_INLINE_BYTES: usize = 2 * 1024;
const OUTPUT_REF_KEY: &str = "__yiOutputRef";
const HISTORY_STRIPPED_KEY: &str = "__yiHistoryStripped";

/// Return true if `path` ends with `.ipynb` (ASCII case-insensitive).
pub fn is_notebook_path(path: &str) -> bool {
    path.trim().to_ascii_lowercase().ends_with(".ipynb")
}

/// Strip a trailing `.ipynb` suffix (ASCII case-insensitive) from a filename or path.
pub fn strip_notebook_ext(name: &str) -> &str {
    let b = name.as_bytes();
    if b.len() >= 6 && b[b.len() - 6..].eq_ignore_ascii_case(b".ipynb") {
        &name[..b.len() - 6]
    } else {
        name
    }
}

/// Payload returned by `notes.notebookOutput` when lazily fetching a detached output slot.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetachedOutput {
    pub ref_id: String,
    pub mime: String,
    pub value: Value,
    pub sha256: String,
    pub bytes: usize,
}

/// Convert an nbformat `string | string[]` field into a single owned `String`.
pub fn normalize_source_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut out = String::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    out.push_str(s);
                }
            }
            out
        }
        _ => String::new(),
    }
}

/// Split plain text into nbformat v4.5 line-array format (preserving `\n` at line ends).
pub fn to_nbformat_source_lines(text: &str) -> Value {
    if text.is_empty() {
        return Value::Array(Vec::new());
    }
    let mut lines: Vec<Value> = Vec::new();
    let mut start = 0usize;
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            lines.push(Value::String(text[start..=idx].to_string()));
            start = idx + 1;
        }
    }
    if start < text.len() {
        lines.push(Value::String(text[start..].to_string()));
    }
    Value::Array(lines)
}

/// Validate nbformat 4.5 cell ID format (`[a-zA-Z0-9-_]{1,64}`).
pub fn is_valid_cell_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn generate_cell_id(seen: &mut HashSet<String>) -> String {
    loop {
        let raw = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("cell-{}", &raw[..8]);
        if seen.insert(id.clone()) {
            return id;
        }
    }
}

fn safe_mime_key(mime: &str) -> String {
    let mut out = String::with_capacity(mime.len());
    for ch in mime.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "data".to_string()
    } else {
        out
    }
}

fn stream_ref_spec(ci: usize, oi: usize, out_obj: &Map<String, Value>) -> (String, String) {
    let stream_name = out_obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("stdout");
    let kind = format!("stream/{stream_name}");
    let id = format!("c{ci}-o{oi}-{}", safe_mime_key(&kind));
    (id, kind)
}

fn traceback_ref_spec(ci: usize, oi: usize) -> (String, String) {
    let kind = "error/traceback".to_string();
    let id = format!("c{ci}-o{oi}-{}", safe_mime_key(&kind));
    (id, kind)
}

fn is_output_ref(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|m| m.contains_key(OUTPUT_REF_KEY))
}

fn is_history_stripped(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|m| m.contains_key(HISTORY_STRIPPED_KEY))
}

fn format_human_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KiB", (bytes + 1023) / 1024)
    } else {
        format!("{bytes} B")
    }
}

fn extract_output_ref(val: &Value) -> Option<(String, String)> {
    let obj = val.as_object()?;
    let inner = obj.get(OUTPUT_REF_KEY)?.as_object()?;
    let id = inner.get("id")?.as_str()?.trim();
    let sha = inner.get("sha256")?.as_str()?.trim();
    if id.is_empty() || sha.is_empty() {
        return None;
    }
    Some((id.to_string(), sha.to_string()))
}

fn value_bytes_and_sha(val: &Value) -> Result<(usize, String)> {
    let serialized = serde_json::to_vec(val)?;
    let len = serialized.len();
    let sha = sha256_hex(&serialized);
    Ok((len, sha))
}

/// Validate that `raw` is a JSON object containing a `"cells"` array (nbformat v4).
pub fn validate_notebook_json(raw: &str) -> Result<Value> {
    let val: Value = serde_json::from_str(raw).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            format!("Invalid notebook JSON: {e}"),
        )
    })?;
    let Some(obj) = val.as_object() else {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            "Notebook root must be a JSON object",
        ));
    };
    if !obj.get("cells").is_some_and(Value::is_array) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            "Notebook JSON must contain a 'cells' array",
        ));
    }
    Ok(val)
}

/// Collect borrowed cell values from nbformat v4 (`cells`) or v3 (`worksheets[].cells`) for read-only traversal.
fn collect_read_cells<'a>(root: &'a Value) -> Vec<(&'a Value, bool)> {
    if let Some(cells) = root.get("cells").and_then(Value::as_array) {
        return cells.iter().map(|c| (c, false)).collect();
    }
    let mut out = Vec::new();
    if let Some(worksheets) = root.get("worksheets").and_then(Value::as_array) {
        for ws in worksheets {
            if let Some(cells) = ws.get("cells").and_then(Value::as_array) {
                for c in cells {
                    out.push((c, true));
                }
            }
        }
    }
    out
}

fn read_cell_type_and_source(cell: &Value, is_v3: bool) -> (&str, String) {
    let raw_type = cell
        .get("cell_type")
        .and_then(Value::as_str)
        .unwrap_or("code");
    if is_v3 && raw_type == "heading" {
        let level = cell
            .get("level")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 6) as usize;
        let text = normalize_source_text(cell.get("source"));
        let prefix = "#".repeat(level);
        return ("markdown", format!("{prefix} {text}"));
    }
    if is_v3 && raw_type == "code" {
        let src = normalize_source_text(cell.get("input").or_else(|| cell.get("source")));
        return ("code", src);
    }
    let src = normalize_source_text(cell.get("source"));
    (raw_type, src)
}

fn extract_kernel_lang(root: &Value) -> Option<String> {
    let meta = root.get("metadata")?.as_object()?;
    if let Some(lang) = meta
        .get("kernelspec")
        .and_then(Value::as_object)
        .and_then(|k| k.get("language"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(lang.to_string());
    }
    meta.get("language_info")
        .and_then(Value::as_object)
        .and_then(|l| l.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn append_capped_utf8(dst: &mut String, src: &str, max_bytes: usize) {
    if dst.len() >= max_bytes || src.is_empty() {
        return;
    }
    let remaining = max_bytes - dst.len();
    if src.len() <= remaining {
        dst.push_str(src);
        return;
    }
    let mut cut = remaining;
    while cut > 0 && !src.is_char_boundary(cut) {
        cut -= 1;
    }
    if cut > 0 {
        dst.push_str(&src[..cut]);
    }
}

fn truncate_utf8(src: &str, max_bytes: usize) -> (String, bool) {
    if src.len() <= max_bytes {
        return (src.to_string(), false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !src.is_char_boundary(cut) {
        cut -= 1;
    }
    (src[..cut].to_string(), true)
}

/// Extract plain-text output from a single cell (stdout/stderr/text-plain/error), capped at `max_bytes`.
/// Never touches base64 images or HTML blobs.
fn extract_cell_plain_outputs(cell: &Value, is_v3: bool, max_bytes: usize) -> String {
    let mut buf = String::new();
    let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
        return buf;
    };
    for out in outputs {
        if buf.len() >= max_bytes {
            break;
        }
        let otype = out
            .get("output_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match otype {
            "stream" => {
                if let Some(t) = out.get("text").filter(|v| !is_output_ref(v)) {
                    let s = normalize_source_text(Some(t));
                    if !s.is_empty() {
                        if !buf.is_empty() {
                            append_capped_utf8(&mut buf, "\n", max_bytes);
                        }
                        append_capped_utf8(&mut buf, &s, max_bytes);
                    }
                }
            }
            "error" | "pyerr" => {
                let ename = out.get("ename").and_then(Value::as_str).unwrap_or("");
                let evalue = out.get("evalue").and_then(Value::as_str).unwrap_or("");
                if !ename.is_empty() || !evalue.is_empty() {
                    if !buf.is_empty() {
                        append_capped_utf8(&mut buf, "\n", max_bytes);
                    }
                    append_capped_utf8(&mut buf, &format!("{ename}: {evalue}"), max_bytes);
                }
                if let Some(tb) = out.get("traceback").filter(|v| !is_output_ref(v)) {
                    let s = normalize_source_text(Some(tb));
                    if !s.is_empty() {
                        append_capped_utf8(&mut buf, "\n", max_bytes);
                        append_capped_utf8(&mut buf, &s, max_bytes);
                    }
                }
            }
            "execute_result" | "display_data" | "pyout" => {
                let text_val = out
                    .get("data")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("text/plain"))
                    .or_else(|| if is_v3 { out.get("text") } else { None });
                if let Some(t) = text_val.filter(|v| !is_output_ref(v)) {
                    let s = normalize_source_text(Some(t));
                    if !s.is_empty() {
                        if !buf.is_empty() {
                            append_capped_utf8(&mut buf, "\n", max_bytes);
                        }
                        append_capped_utf8(&mut buf, &s, max_bytes);
                    }
                }
            }
            _ => {}
        }
    }
    buf
}

/// Skinny indexer for `.ipynb` files (nbformat v4 + read-only v3 compat).
/// Indexes Markdown/Code source and <=2 KiB/cell plain-text outputs (capped at 64 KiB total);
/// never indexes base64 images or HTML blobs.
pub fn index_notebook_from_raw(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    md: &std::fs::Metadata,
    in_trash: bool,
) -> IndexedNote {
    let mtime_ms = meta_mtime_ms(md);
    let created_ms = md
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(mtime_ms);
    index_notebook_from_raw_with_times(
        vault_id,
        rel_path,
        raw,
        md.len(),
        created_ms,
        mtime_ms,
        in_trash,
    )
}

/// Synthetic/direct variant of [`index_notebook_from_raw`] usable without an on-disk `Metadata`.
pub fn index_notebook_from_raw_with_times(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    size_bytes: u64,
    created_at: i64,
    updated_at: i64,
    in_trash: bool,
) -> IndexedNote {
    let etag = make_etag(updated_at, raw.as_bytes());
    let display_rel = rel_path.strip_prefix(".trash/").unwrap_or(rel_path);
    let (folder, file_name) = match display_rel.rsplit_once('/') {
        Some((f, n)) => (f.to_string(), n),
        None => (String::new(), display_rel),
    };
    let stem = strip_notebook_ext(file_name);

    let parsed = serde_json::from_str::<Value>(raw).ok();
    let Some(root) = parsed else {
        let title = stem.to_string();
        let meta = NoteMeta {
            vault_id: vault_id.to_string(),
            path: rel_path.to_string(),
            folder,
            title: title.clone(),
            excerpt: String::new(),
            status: None,
            priority: None,
            project: None,
            due: None,
            pinned: false,
            tags: Vec::new(),
            checks_done: 0,
            checks_total: 0,
            created_at,
            updated_at,
            size_bytes,
            etag,
            sessions: Vec::new(),
            in_trash,
            doc_kind: "notebook".into(),
            cell_count: Some(0),
            kernel_lang: None,
            artifact_type: None,
        };
        return IndexedNote {
            meta,
            properties: Map::new(),
            outline: Vec::new(),
            outlinks: Vec::new(),
            frontmatter_lines: 0,
            body_lower: String::new(),
            title_lower: nfc_lower(&title),
            raw_len: size_bytes,
            mtime_ms: updated_at,
        };
    };

    let yi_props: Map<String, Value> = root
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("yi_console"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let kernel_lang = extract_kernel_lang(&root);
    let cells = collect_read_cells(&root);
    let cell_count = cells.len();

    let mut first_h1: Option<String> = None;
    let mut outline: Vec<OutlineHeading> = Vec::new();
    let mut outlinks: Vec<OutlinkRef> = Vec::new();
    let mut tags = prop_tags(&yi_props);
    let mut checks_done = 0usize;
    let mut checks_total = 0usize;
    let mut excerpt_md = String::new();
    let mut excerpt_code = String::new();
    let mut body_buf = String::new();

    for (ci, (cell, is_v3)) in cells.iter().enumerate() {
        let (cell_type, source) = read_cell_type_and_source(cell, *is_v3);
        let cell_line = ci + 1;

        if !source.is_empty() {
            if !body_buf.is_empty() {
                append_capped_utf8(&mut body_buf, "\n", MAX_NOTEBOOK_INDEX_BYTES);
            }
            append_capped_utf8(&mut body_buf, &source, MAX_NOTEBOOK_INDEX_BYTES);
        }

        if cell_type == "markdown" {
            for h in parse_outline(&source, 0) {
                if first_h1.is_none() && h.level == 1 {
                    first_h1 = Some(h.text.clone());
                }
                outline.push(OutlineHeading {
                    level: h.level,
                    text: h.text,
                    line: cell_line,
                });
            }
            for mut link in parse_wikilinks(&source, 0) {
                link.line = cell_line;
                outlinks.push(link);
            }
            for t in parse_inline_tags(&source) {
                if !tags.iter().any(|x| x == &t) {
                    tags.push(t);
                }
            }
            let (d, t) = count_checks(&source);
            checks_done += d;
            checks_total += t;
            if excerpt_md.len() < 1024 && !source.trim().is_empty() {
                if !excerpt_md.is_empty() {
                    excerpt_md.push('\n');
                }
                excerpt_md.push_str(&source);
            }
        } else if cell_type == "code" {
            if excerpt_code.len() < 512 && !source.trim().is_empty() {
                if !excerpt_code.is_empty() {
                    excerpt_code.push('\n');
                }
                excerpt_code.push_str(&source);
            }
            if body_buf.len() < MAX_NOTEBOOK_INDEX_BYTES {
                let plain_out = extract_cell_plain_outputs(cell, *is_v3, MAX_CELL_OUTPUT_INDEX_BYTES);
                if !plain_out.is_empty() {
                    if !body_buf.is_empty() {
                        append_capped_utf8(&mut body_buf, "\n", MAX_NOTEBOOK_INDEX_BYTES);
                    }
                    append_capped_utf8(&mut body_buf, &plain_out, MAX_NOTEBOOK_INDEX_BYTES);
                }
            }
        }
    }

    let title = prop_string(&yi_props, "title")
        .or(first_h1)
        .unwrap_or_else(|| stem.to_string());
    let status = normalize_status(prop_string(&yi_props, "status"));
    let priority = normalize_priority(prop_string(&yi_props, "priority"));
    let project = prop_string(&yi_props, "project");
    let due = prop_string(&yi_props, "due");
    let pinned = prop_bool(&yi_props, "pinned");
    let artifact_type = prop_string(&yi_props, "artifact_type");

    let excerpt_src = if !excerpt_md.is_empty() {
        &excerpt_md
    } else {
        &excerpt_code
    };
    let excerpt = make_excerpt(excerpt_src, 160);

    let meta = NoteMeta {
        vault_id: vault_id.to_string(),
        path: rel_path.to_string(),
        folder,
        title: title.clone(),
        excerpt,
        status,
        priority,
        project,
        due,
        pinned,
        tags,
        checks_done,
        checks_total,
        created_at,
        updated_at,
        size_bytes,
        etag,
        sessions: Vec::new(),
        in_trash,
        doc_kind: "notebook".into(),
        cell_count: Some(cell_count),
        kernel_lang,
        artifact_type,
    };

    IndexedNote {
        meta,
        properties: yi_props,
        outline,
        outlinks,
        frontmatter_lines: 0,
        body_lower: nfc_lower(&body_buf),
        title_lower: nfc_lower(&title),
        raw_len: size_bytes,
        mtime_ms: updated_at,
    }
}

/// Replace any output value (`outputs[oi].data[mime]`, `outputs[oi].text`, `outputs[oi].traceback`)
/// exceeding `max_inline_bytes` with a `{ "__yiOutputRef": { "id", "mime", "bytes", "sha256" } }` placeholder.
/// Passing `max_inline_bytes == 0` disables detachment and returns the raw string untouched.
pub fn detach_large_outputs(raw: &str, max_inline_bytes: usize) -> Result<(String, usize)> {
    if max_inline_bytes == 0 {
        return Ok((raw.to_string(), 0));
    }
    let mut root: Value = serde_json::from_str(raw).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            format!("Invalid notebook JSON: {e}"),
        )
    })?;
    let mut detached = 0usize;

    if let Some(cells) = root.get_mut("cells").and_then(Value::as_array_mut) {
        for (ci, cell) in cells.iter_mut().enumerate() {
            let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
                continue;
            };
            for (oi, output) in outputs.iter_mut().enumerate() {
                let Some(out_obj) = output.as_object_mut() else {
                    continue;
                };
                if let Some(data_obj) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                    for (mime, val) in data_obj.iter_mut() {
                        if is_output_ref(val) {
                            continue;
                        }
                        let (bytes, sha) = value_bytes_and_sha(val)?;
                        if bytes > max_inline_bytes {
                            let id = format!("c{ci}-o{oi}-{}", safe_mime_key(mime));
                            *val = json!({
                                OUTPUT_REF_KEY: {
                                    "id": id,
                                    "mime": mime,
                                    "bytes": bytes,
                                    "sha256": sha,
                                }
                            });
                            detached += 1;
                        }
                    }
                }
                let (stream_id, stream_mime) = stream_ref_spec(ci, oi, out_obj);
                if let Some(text_val) = out_obj.get_mut("text") {
                    if !is_output_ref(text_val) {
                        let (bytes, sha) = value_bytes_and_sha(text_val)?;
                        if bytes > max_inline_bytes {
                            *text_val = json!({
                                OUTPUT_REF_KEY: {
                                    "id": stream_id,
                                    "mime": stream_mime,
                                    "bytes": bytes,
                                    "sha256": sha,
                                }
                            });
                            detached += 1;
                        }
                    }
                }
                let (tb_id, tb_mime) = traceback_ref_spec(ci, oi);
                if let Some(tb_val) = out_obj.get_mut("traceback") {
                    if !is_output_ref(tb_val) {
                        let (bytes, sha) = value_bytes_and_sha(tb_val)?;
                        if bytes > max_inline_bytes {
                            *tb_val = json!({
                                OUTPUT_REF_KEY: {
                                    "id": tb_id,
                                    "mime": tb_mime,
                                    "bytes": bytes,
                                    "sha256": sha,
                                }
                            });
                            detached += 1;
                        }
                    }
                }
            }
        }
    }

    if detached == 0 {
        return Ok((raw.to_string(), 0));
    }
    Ok((serde_json::to_string_pretty(&root)?, detached))
}

/// Lazily extract a single detached output from disk raw notebook JSON by `ref_id`.
/// Validates optional `expected_sha256` (returning `CONFLICT` on mismatch) and enforces `<= 10 MiB`.
pub fn extract_detached_output(
    disk_raw: &str,
    ref_id: &str,
    expected_sha256: Option<&str>,
) -> Result<DetachedOutput> {
    let root = validate_notebook_json(disk_raw)?;
    let target_id = ref_id.trim();
    if target_id.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "common.missingParam",
            "Missing parameter: refId",
        )
        .param("param", "refId"));
    }

    let cells = root["cells"].as_array().unwrap();
    for (ci, cell) in cells.iter().enumerate() {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        for (oi, output) in outputs.iter().enumerate() {
            let Some(out_obj) = output.as_object() else {
                continue;
            };
            if let Some(data_obj) = out_obj.get("data").and_then(Value::as_object) {
                for (mime, val) in data_obj {
                    let id = format!("c{ci}-o{oi}-{}", safe_mime_key(mime));
                    if id == target_id {
                        return finalize_detached_output(id, mime.clone(), val, expected_sha256);
                    }
                }
            }
            if let Some(text_val) = out_obj.get("text") {
                let (id, mime) = stream_ref_spec(ci, oi, out_obj);
                if id == target_id {
                    return finalize_detached_output(id, mime, text_val, expected_sha256);
                }
            }
            if let Some(tb_val) = out_obj.get("traceback") {
                let (id, mime) = traceback_ref_spec(ci, oi);
                if id == target_id {
                    return finalize_detached_output(id, mime, tb_val, expected_sha256);
                }
            }
        }
    }

    if expected_sha256.is_some_and(|s| !s.trim().is_empty()) {
        bail!(AppError::coded(
            error_codes::CONFLICT,
            "notes.conflict",
            format!("Notebook output reference '{target_id}' is stale or no longer exists on disk"),
        ));
    }
    bail!(AppError::coded(
        error_codes::NOT_FOUND,
        "notes.outputNotFound",
        format!("Notebook output reference not found: {target_id}"),
    ));
}

fn finalize_detached_output(
    ref_id: String,
    mime: String,
    val: &Value,
    expected_sha256: Option<&str>,
) -> Result<DetachedOutput> {
    let (bytes, sha256) = value_bytes_and_sha(val)?;
    if let Some(exp) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        if !exp.eq_ignore_ascii_case(&sha256) {
            bail!(AppError::coded(
                error_codes::CONFLICT,
                "notes.conflict",
                format!("Notebook output '{ref_id}' changed on disk (sha256 mismatch)"),
            ));
        }
    }
    if bytes > MAX_SINGLE_OUTPUT_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.outputTooLarge",
            "Notebook output exceeds 10 MiB limit",
        ));
    }
    Ok(DetachedOutput {
        ref_id,
        mime,
        value: val.clone(),
        sha256,
        bytes,
    })
}

fn has_any_output_ref_in_outputs(root: &Value) -> bool {
    let Some(cells) = root.get("cells").and_then(Value::as_array) else {
        return false;
    };
    for cell in cells {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        for output in outputs {
            if contains_key_recursive(output, OUTPUT_REF_KEY) {
                return true;
            }
        }
    }
    false
}

fn contains_key_recursive(val: &Value, key: &str) -> bool {
    match val {
        Value::Object(map) => {
            if map.contains_key(key) {
                return true;
            }
            map.values().any(|v| contains_key_recursive(v, key))
        }
        Value::Array(arr) => arr.iter().any(|v| contains_key_recursive(v, key)),
        _ => false,
    }
}

/// Losslessly rehydrate every `{ "__yiOutputRef": ... }` placeholder in `incoming_raw` from
/// `disk_raw`'s original outputs using `(ref_id, sha256)` with a `sha256` fallback.
/// Supports reordered cells, inserted cells, and duplicated cells sharing the same `ref_id`.
/// Returns `CONFLICT` if ANY placeholder cannot be resolved (never persists placeholders to disk).
pub fn rehydrate_outputs_from_disk(incoming_raw: &str, disk_raw: Option<&str>) -> Result<String> {
    let mut incoming = validate_notebook_json(incoming_raw)?;
    if !has_any_output_ref_in_outputs(&incoming) {
        return Ok(incoming_raw.to_string());
    }

    let mut by_id_sha: HashMap<(String, String), (Value, usize)> = HashMap::new();
    let mut by_sha: HashMap<String, (Value, usize)> = HashMap::new();

    if let Some(disk_str) = disk_raw {
        if let Ok(disk_val) = serde_json::from_str::<Value>(disk_str) {
            if let Some(cells) = disk_val.get("cells").and_then(Value::as_array) {
                for (ci, cell) in cells.iter().enumerate() {
                    let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
                        continue;
                    };
                    for (oi, output) in outputs.iter().enumerate() {
                        let Some(out_obj) = output.as_object() else {
                            continue;
                        };
                        if let Some(data_obj) = out_obj.get("data").and_then(Value::as_object) {
                            for (mime, val) in data_obj {
                                if is_output_ref(val) {
                                    continue;
                                }
                                if let Ok((bytes, sha)) = value_bytes_and_sha(val) {
                                    let id = format!("c{ci}-o{oi}-{}", safe_mime_key(mime));
                                    by_id_sha.insert((id, sha.clone()), (val.clone(), bytes));
                                    by_sha.entry(sha).or_insert_with(|| (val.clone(), bytes));
                                }
                            }
                        }
                        if let Some(text_val) = out_obj.get("text").filter(|v| !is_output_ref(v)) {
                            if let Ok((bytes, sha)) = value_bytes_and_sha(text_val) {
                                let (id, _) = stream_ref_spec(ci, oi, out_obj);
                                by_id_sha.insert((id, sha.clone()), (text_val.clone(), bytes));
                                by_sha.entry(sha).or_insert_with(|| (text_val.clone(), bytes));
                            }
                        }
                        if let Some(tb_val) = out_obj.get("traceback").filter(|v| !is_output_ref(v)) {
                            if let Ok((bytes, sha)) = value_bytes_and_sha(tb_val) {
                                let (id, _) = traceback_ref_spec(ci, oi);
                                by_id_sha.insert((id, sha.clone()), (tb_val.clone(), bytes));
                                by_sha.entry(sha).or_insert_with(|| (tb_val.clone(), bytes));
                            }
                        }
                    }
                }
            }
        }
    }

    // Track cumulative serialized byte budget across rehydrated slots so repeated placeholders
    // cannot trigger memory amplification before final serialization size checks.
    let mut running_bytes: usize = incoming_raw.len();
    let mut resolve_slot = |slot: &mut Value| -> Result<()> {
        if !is_output_ref(slot) {
            return Ok(());
        }
        let Some((ref_id, sha256)) = extract_output_ref(slot) else {
            bail!(AppError::coded(
                error_codes::CONFLICT,
                "notes.conflict",
                "Malformed detached notebook output reference",
            ));
        };
        let sha_low = sha256.to_ascii_lowercase();
        let found = by_id_sha
            .get(&(ref_id.clone(), sha_low.clone()))
            .or_else(|| by_sha.get(&sha_low));
        let Some((original, orig_bytes)) = found else {
            bail!(AppError::coded(
                error_codes::CONFLICT,
                "notes.conflict",
                format!("Unresolved detached notebook output reference: {ref_id}"),
            ));
        };
        let placeholder_bytes = serde_json::to_vec(slot).map(|v| v.len()).unwrap_or(0);
        let next_bytes = running_bytes
            .saturating_sub(placeholder_bytes)
            .saturating_add(*orig_bytes);
        if next_bytes > MAX_NOTEBOOK_BYTES {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.notebookTooLarge",
                "Notebook exceeds 20 MiB size limit",
            ));
        }
        running_bytes = next_bytes;
        *slot = original.clone();
        Ok(())
    };

    if let Some(cells) = incoming.get_mut("cells").and_then(Value::as_array_mut) {
        for cell in cells.iter_mut() {
            let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
                continue;
            };
            for output in outputs.iter_mut() {
                if let Some(out_obj) = output.as_object_mut() {
                    if let Some(data_obj) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                        for val in data_obj.values_mut() {
                            resolve_slot(val)?;
                        }
                    }
                    if let Some(text_val) = out_obj.get_mut("text") {
                        resolve_slot(text_val)?;
                    }
                    if let Some(tb_val) = out_obj.get_mut("traceback") {
                        resolve_slot(tb_val)?;
                    }
                }
            }
        }
    }

    // Defensive invariant: never allow any leftover internal placeholder anywhere in outputs.
    if has_any_output_ref_in_outputs(&incoming) {
        bail!(AppError::coded(
            error_codes::CONFLICT,
            "notes.conflict",
            "Notebook still contains unresolved detached output placeholders",
        ));
    }

    let pretty = serde_json::to_string_pretty(&incoming)?;
    if pretty.len() <= MAX_NOTEBOOK_BYTES {
        return Ok(pretty);
    }
    let compact = serde_json::to_string(&incoming)?;
    if compact.len() > MAX_NOTEBOOK_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.notebookTooLarge",
            "Notebook exceeds 20 MiB size limit",
        ));
    }
    Ok(compact)
}

/// Strip outputs larger than `HISTORY_STRIP_OUTPUT_BYTES` (32 KiB) so SQLite `TEXT` history
/// stays compact and pure UTF-8, recording each stripped output's `sha256` for lossless rehydration.
pub fn strip_outputs_for_history(raw: &str) -> String {
    let Ok(mut root) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    let mut changed = false;

    if let Some(cells) = root.get_mut("cells").and_then(Value::as_array_mut) {
        for (ci, cell) in cells.iter_mut().enumerate() {
            let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
                continue;
            };
            for (oi, output) in outputs.iter_mut().enumerate() {
                let Some(out_obj) = output.as_object_mut() else {
                    continue;
                };
                if let Some(data_obj) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                    for (mime, val) in data_obj.iter_mut() {
                        if is_history_stripped(val) {
                            continue;
                        }
                        if let Ok((bytes, sha)) = value_bytes_and_sha(val) {
                            if bytes > HISTORY_STRIP_OUTPUT_BYTES {
                                *val = json!({
                                    HISTORY_STRIPPED_KEY: true,
                                    "mime": mime,
                                    "bytes": bytes,
                                    "sha256": sha,
                                });
                                changed = true;
                            }
                        }
                    }
                }
                let (_, stream_mime) = stream_ref_spec(ci, oi, out_obj);
                if let Some(text_val) = out_obj.get_mut("text") {
                    if !is_history_stripped(text_val) {
                        if let Ok((bytes, sha)) = value_bytes_and_sha(text_val) {
                            if bytes > HISTORY_STRIP_OUTPUT_BYTES {
                                *text_val = json!({
                                    HISTORY_STRIPPED_KEY: true,
                                    "mime": stream_mime,
                                    "bytes": bytes,
                                    "sha256": sha,
                                });
                                changed = true;
                            }
                        }
                    }
                }
                let (_, tb_mime) = traceback_ref_spec(ci, oi);
                if let Some(tb_val) = out_obj.get_mut("traceback") {
                    if !is_history_stripped(tb_val) {
                        if let Ok((bytes, sha)) = value_bytes_and_sha(tb_val) {
                            if bytes > HISTORY_STRIP_OUTPUT_BYTES {
                                *tb_val = json!({
                                    HISTORY_STRIPPED_KEY: true,
                                    "mime": tb_mime,
                                    "bytes": bytes,
                                    "sha256": sha,
                                });
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
    }

    if !changed {
        return raw.to_string();
    }
    serde_json::to_string(&root).unwrap_or_else(|_| raw.to_string())
}

fn has_any_history_stripped_in_outputs(root: &Value) -> bool {
    let Some(cells) = root.get("cells").and_then(Value::as_array) else {
        return false;
    };
    for cell in cells {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        for output in outputs {
            if contains_key_recursive(output, HISTORY_STRIPPED_KEY) {
                return true;
            }
        }
    }
    false
}

fn collect_disk_outputs_by_sha(disk_raw: Option<&str>) -> HashMap<String, Value> {
    let mut by_sha = HashMap::new();
    let Some(disk_str) = disk_raw else {
        return by_sha;
    };
    let Ok(disk_val) = serde_json::from_str::<Value>(disk_str) else {
        return by_sha;
    };
    let Some(cells) = disk_val.get("cells").and_then(Value::as_array) else {
        return by_sha;
    };
    for cell in cells {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        for output in outputs {
            let Some(out_obj) = output.as_object() else {
                continue;
            };
            if let Some(data_obj) = out_obj.get("data").and_then(Value::as_object) {
                for val in data_obj.values() {
                    if is_output_ref(val) || is_history_stripped(val) {
                        continue;
                    }
                    if let Ok((_, sha)) = value_bytes_and_sha(val) {
                        by_sha.entry(sha).or_insert_with(|| val.clone());
                    }
                }
            }
            if let Some(text_val) = out_obj
                .get("text")
                .filter(|v| !is_output_ref(v) && !is_history_stripped(v))
            {
                if let Ok((_, sha)) = value_bytes_and_sha(text_val) {
                    by_sha.entry(sha).or_insert_with(|| text_val.clone());
                }
            }
            if let Some(tb_val) = out_obj
                .get("traceback")
                .filter(|v| !is_output_ref(v) && !is_history_stripped(v))
            {
                if let Ok((_, sha)) = value_bytes_and_sha(tb_val) {
                    by_sha.entry(sha).or_insert_with(|| tb_val.clone());
                }
            }
        }
    }
    by_sha
}

/// Restore a notebook history snapshot for `notes.undo` or `notes.history.restore`:
/// - Rehydrates any `__yiHistoryStripped` slot whose `sha256` still exists in `current_disk_raw`
///   so untouched large charts/outputs are preserved losslessly.
/// - For stripped slots no longer present on disk, removes `__yiHistoryStripped` and writes valid
///   nbformat v4 placeholder text so internal markers NEVER leak onto disk.
pub fn restore_history_snapshot(
    snapshot_raw: &str,
    current_disk_raw: Option<&str>,
) -> Result<String> {
    let mut root = validate_notebook_json(snapshot_raw)?;
    if !has_any_history_stripped_in_outputs(&root) {
        return Ok(snapshot_raw.to_string());
    }
    let by_sha = collect_disk_outputs_by_sha(current_disk_raw);

    if let Some(cells) = root.get_mut("cells").and_then(Value::as_array_mut) {
        for cell in cells.iter_mut() {
            let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
                continue;
            };
            for output in outputs.iter_mut() {
                let Some(out_obj) = output.as_object_mut() else {
                    continue;
                };
                if let Some(data_obj) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                    let mut to_remove: Vec<(String, usize)> = Vec::new();
                    for (mime, val) in data_obj.iter_mut() {
                        if !is_history_stripped(val) {
                            continue;
                        }
                        let sha_opt = val
                            .get("sha256")
                            .and_then(Value::as_str)
                            .map(str::to_ascii_lowercase);
                        if let Some(restored) = sha_opt.as_deref().and_then(|s| by_sha.get(s)) {
                            *val = restored.clone();
                        } else {
                            let bytes = val.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
                            to_remove.push((mime.clone(), bytes));
                        }
                    }
                    if !to_remove.is_empty() {
                        let mut notices: Vec<String> = Vec::with_capacity(to_remove.len());
                        for (mime, bytes) in to_remove {
                            data_obj.remove(&mime);
                            notices.push(format!(
                                "[Output omitted from history snapshot ({mime}, {})]",
                                format_human_bytes(bytes)
                            ));
                        }
                        let notice_text = notices.join("\n");
                        let existing_plain = data_obj
                            .get("text/plain")
                            .map(|v| normalize_source_text(Some(v)))
                            .unwrap_or_default();
                        let combined = if existing_plain.trim().is_empty() {
                            notice_text
                        } else {
                            format!("{}\n{}", existing_plain.trim_end(), notice_text)
                        };
                        data_obj.insert("text/plain".into(), to_nbformat_source_lines(&combined));
                    }
                }
                if let Some(text_val) = out_obj.get_mut("text") {
                    if is_history_stripped(text_val) {
                        let sha_opt = text_val
                            .get("sha256")
                            .and_then(Value::as_str)
                            .map(str::to_ascii_lowercase);
                        if let Some(restored) = sha_opt.as_deref().and_then(|s| by_sha.get(s)) {
                            *text_val = restored.clone();
                        } else {
                            let bytes = text_val.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let mime = text_val
                                .get("mime")
                                .and_then(Value::as_str)
                                .unwrap_or("stream/stdout");
                            let msg = format!(
                                "[Output omitted from history snapshot ({mime}, {})]\n",
                                format_human_bytes(bytes)
                            );
                            *text_val = Value::Array(vec![Value::String(msg)]);
                        }
                    }
                }
                if let Some(tb_val) = out_obj.get_mut("traceback") {
                    if is_history_stripped(tb_val) {
                        let sha_opt = tb_val
                            .get("sha256")
                            .and_then(Value::as_str)
                            .map(str::to_ascii_lowercase);
                        if let Some(restored) = sha_opt.as_deref().and_then(|s| by_sha.get(s)) {
                            *tb_val = restored.clone();
                        } else {
                            let bytes = tb_val.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let msg = format!(
                                "[Output omitted from history snapshot (error/traceback, {})]",
                                format_human_bytes(bytes)
                            );
                            *tb_val = Value::Array(vec![Value::String(msg)]);
                        }
                    }
                }
            }
        }
    }

    if has_any_history_stripped_in_outputs(&root) {
        bail!(AppError::coded(
            error_codes::INTERNAL,
            "notes.invalidNotebook",
            "Restored notebook snapshot still contains stripped history markers",
        ));
    }

    Ok(serde_json::to_string_pretty(&root)?)
}

/// Detach outputs larger than `max_inline_bytes` in `proposed_raw` into `__yiOutputRef`
/// placeholders ONLY when an identical output (`sha256`) already exists on disk in `disk_raw`.
/// Keeps `confirm`-mode `pending_writes.proposed_raw` compact while guaranteeing lossless
/// rehydration on approval via `rehydrate_outputs_from_disk`.
pub fn detach_disk_matching_outputs(
    proposed_raw: &str,
    disk_raw: &str,
    max_inline_bytes: usize,
) -> Result<String> {
    if max_inline_bytes == 0 {
        return Ok(proposed_raw.to_string());
    }
    let mut proposed = validate_notebook_json(proposed_raw)?;
    let disk = validate_notebook_json(disk_raw)?;

    let mut disk_by_sha: HashMap<String, (String, String)> = HashMap::new();
    if let Some(cells) = disk.get("cells").and_then(Value::as_array) {
        for (ci, cell) in cells.iter().enumerate() {
            let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
                continue;
            };
            for (oi, output) in outputs.iter().enumerate() {
                let Some(out_obj) = output.as_object() else {
                    continue;
                };
                if let Some(data_obj) = out_obj.get("data").and_then(Value::as_object) {
                    for (mime, val) in data_obj {
                        if is_output_ref(val) {
                            continue;
                        }
                        if let Ok((_, sha)) = value_bytes_and_sha(val) {
                            let id = format!("c{ci}-o{oi}-{}", safe_mime_key(mime));
                            disk_by_sha.entry(sha).or_insert((id, mime.clone()));
                        }
                    }
                }
                if let Some(text_val) = out_obj.get("text").filter(|v| !is_output_ref(v)) {
                    if let Ok((_, sha)) = value_bytes_and_sha(text_val) {
                        let (id, mime) = stream_ref_spec(ci, oi, out_obj);
                        disk_by_sha.entry(sha).or_insert((id, mime));
                    }
                }
                if let Some(tb_val) = out_obj.get("traceback").filter(|v| !is_output_ref(v)) {
                    if let Ok((_, sha)) = value_bytes_and_sha(tb_val) {
                        let (id, mime) = traceback_ref_spec(ci, oi);
                        disk_by_sha.entry(sha).or_insert((id, mime));
                    }
                }
            }
        }
    }

    if disk_by_sha.is_empty() {
        return Ok(proposed_raw.to_string());
    }

    let mut detached = 0usize;
    if let Some(cells) = proposed.get_mut("cells").and_then(Value::as_array_mut) {
        for cell in cells.iter_mut() {
            let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
                continue;
            };
            for output in outputs.iter_mut() {
                let Some(out_obj) = output.as_object_mut() else {
                    continue;
                };
                if let Some(data_obj) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                    for (mime, val) in data_obj.iter_mut() {
                        if is_output_ref(val) {
                            continue;
                        }
                        let (bytes, sha) = value_bytes_and_sha(val)?;
                        if bytes > max_inline_bytes {
                            if let Some((disk_id, _)) = disk_by_sha.get(&sha) {
                                *val = json!({
                                    OUTPUT_REF_KEY: {
                                        "id": disk_id,
                                        "mime": mime,
                                        "bytes": bytes,
                                        "sha256": sha,
                                    }
                                });
                                detached += 1;
                            }
                        }
                    }
                }
                if let Some(text_val) = out_obj.get_mut("text") {
                    if !is_output_ref(text_val) {
                        let (bytes, sha) = value_bytes_and_sha(text_val)?;
                        if bytes > max_inline_bytes {
                            if let Some((disk_id, disk_mime)) = disk_by_sha.get(&sha) {
                                *text_val = json!({
                                    OUTPUT_REF_KEY: {
                                        "id": disk_id,
                                        "mime": disk_mime,
                                        "bytes": bytes,
                                        "sha256": sha,
                                    }
                                });
                                detached += 1;
                            }
                        }
                    }
                }
                if let Some(tb_val) = out_obj.get_mut("traceback") {
                    if !is_output_ref(tb_val) {
                        let (bytes, sha) = value_bytes_and_sha(tb_val)?;
                        if bytes > max_inline_bytes {
                            if let Some((disk_id, disk_mime)) = disk_by_sha.get(&sha) {
                                *tb_val = json!({
                                    OUTPUT_REF_KEY: {
                                        "id": disk_id,
                                        "mime": disk_mime,
                                        "bytes": bytes,
                                        "sha256": sha,
                                    }
                                });
                                detached += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    if detached == 0 {
        return Ok(proposed_raw.to_string());
    }
    Ok(serde_json::to_string_pretty(&proposed)?)
}

fn canonical_slot_sha(val: &Value) -> String {
    if let Some((_, sha)) = extract_output_ref(val) {
        return sha.to_ascii_lowercase();
    }
    value_bytes_and_sha(val)
        .map(|(_, sha)| sha)
        .unwrap_or_default()
}

fn canonical_outputs_fingerprint(cell: &Value) -> Vec<String> {
    let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
        return Vec::new();
    };
    outputs
        .iter()
        .map(|out| {
            let otype = out
                .get("output_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut parts: Vec<String> = vec![otype.to_string()];
            if let Some(data) = out.get("data").and_then(Value::as_object) {
                let mut keys: Vec<&String> = data.keys().collect();
                keys.sort();
                for k in keys {
                    if let Some(v) = data.get(k) {
                        parts.push(format!("d:{k}={}", canonical_slot_sha(v)));
                    }
                }
            }
            if let Some(t) = out.get("text") {
                let name = out.get("name").and_then(Value::as_str).unwrap_or("stdout");
                parts.push(format!("s:{name}={}", canonical_slot_sha(t)));
            }
            if let Some(tb) = out.get("traceback") {
                parts.push(format!("e={}", canonical_slot_sha(tb)));
            }
            parts.join("|")
        })
        .collect()
}

/// Produce a compact cell-level structural diff summary between two `.ipynb` JSON strings
/// (comparing outputs via canonical SHA-256 so detached `__yiOutputRef` placeholders match
/// untouched disk outputs without false positives or Base64 leakage).
pub fn summarize_notebook_diff(base_raw: &str, proposed_raw: &str) -> String {
    let (Ok(base_val), Ok(prop_val)) = (
        serde_json::from_str::<Value>(base_raw),
        serde_json::from_str::<Value>(proposed_raw),
    ) else {
        return "Update notebook".to_string();
    };
    let base_cells = base_val
        .get("cells")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prop_cells = prop_val
        .get("cells")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let cell_key = |cell: &Value, idx: usize| -> String {
        cell.get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| format!("id:{id}"))
            .unwrap_or_else(|| format!("pos:{idx}"))
    };

    let base_map: HashMap<String, (usize, &Value)> = base_cells
        .iter()
        .enumerate()
        .map(|(i, c)| (cell_key(c, i), (i, c)))
        .collect();
    let prop_keys: HashSet<String> = prop_cells
        .iter()
        .enumerate()
        .map(|(i, c)| cell_key(c, i))
        .collect();

    let mut added = 0usize;
    let mut removed = 0usize;
    let mut edited = 0usize;
    let mut outputs_cleared = 0usize;
    let mut outputs_changed = 0usize;
    let mut surviving_base_order: Vec<usize> = Vec::new();

    for (k, _) in &base_map {
        if !prop_keys.contains(k) {
            removed += 1;
        }
    }

    for (pi, pcell) in prop_cells.iter().enumerate() {
        let key = cell_key(pcell, pi);
        let Some((bi, bcell)) = base_map.get(&key) else {
            added += 1;
            continue;
        };
        surviving_base_order.push(*bi);

        let btype = bcell.get("cell_type").and_then(Value::as_str).unwrap_or("");
        let ptype = pcell.get("cell_type").and_then(Value::as_str).unwrap_or("");
        let bsrc = normalize_source_text(bcell.get("source"));
        let psrc = normalize_source_text(pcell.get("source"));
        if btype != ptype || bsrc != psrc {
            edited += 1;
        }
        let bout = canonical_outputs_fingerprint(bcell);
        let pout = canonical_outputs_fingerprint(pcell);
        if bout != pout {
            if !bout.is_empty() && pout.is_empty() {
                outputs_cleared += 1;
            } else {
                outputs_changed += 1;
            }
        }
    }

    let reordered = surviving_base_order.windows(2).any(|w| w[0] > w[1]);
    let mut parts: Vec<String> = Vec::new();
    if added > 0 {
        parts.push(format!("+{added} cell{}", if added == 1 { "" } else { "s" }));
    }
    if removed > 0 {
        parts.push(format!("-{removed} cell{}", if removed == 1 { "" } else { "s" }));
    }
    if edited > 0 {
        parts.push(format!("{edited} edited"));
    }
    if outputs_cleared > 0 {
        parts.push(format!("{outputs_cleared} outputs cleared"));
    }
    if outputs_changed > 0 {
        parts.push(format!("{outputs_changed} outputs updated"));
    }
    if reordered {
        parts.push("reordered".to_string());
    }

    let total = prop_cells.len();
    if parts.is_empty() {
        if base_val.get("metadata") != prop_val.get("metadata") {
            format!("Notebook diff: metadata updated ({total} cells)")
        } else {
            format!("Notebook diff: no cell changes ({total} cells)")
        }
    } else {
        format!("Notebook diff: {} ({total} cells)", parts.join(", "))
    }
}

fn normalize_single_cell(spec: &Value, seen_ids: &mut HashSet<String>) -> Result<Value> {
    let Some(obj) = spec.as_object() else {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            "Each notebook cell must be a JSON object",
        ));
    };
    let cell_type = obj
        .get("cell_type")
        .or_else(|| obj.get("cellType"))
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("code")
        .trim()
        .to_ascii_lowercase();
    let canonical_type = match cell_type.as_str() {
        "markdown" | "md" => "markdown",
        "raw" => "raw",
        "code" => "code",
        other => bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            format!("Unsupported notebook cell_type: {other}"),
        )),
    };

    let id = match obj.get("id").and_then(Value::as_str) {
        Some(existing) if is_valid_cell_id(existing) && seen_ids.insert(existing.to_string()) => {
            existing.to_string()
        }
        _ => generate_cell_id(seen_ids),
    };

    let source_text = normalize_source_text(obj.get("source").or_else(|| obj.get("content")));
    let source = to_nbformat_source_lines(&source_text);
    let metadata = obj
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut out = Map::new();
    out.insert("id".into(), Value::String(id));
    out.insert("cell_type".into(), Value::String(canonical_type.into()));
    out.insert("metadata".into(), Value::Object(metadata));
    out.insert("source".into(), source);

    if canonical_type == "code" {
        let exec = obj
            .get("execution_count")
            .or_else(|| obj.get("executionCount"))
            .cloned()
            .unwrap_or(Value::Null);
        let outputs = obj
            .get("outputs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        out.insert("execution_count".into(), exec);
        out.insert("outputs".into(), Value::Array(outputs));
    } else if let Some(att) = obj.get("attachments").filter(|v| v.is_object()) {
        out.insert("attachments".into(), att.clone());
    }

    Ok(Value::Object(out))
}

fn kernelspec_for_lang(lang_opt: Option<&str>) -> (Value, Value) {
    let raw = lang_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("python");
    match raw.to_ascii_lowercase().as_str() {
        "python" | "python3" | "py" => (
            json!({ "display_name": "Python 3", "language": "python", "name": "python3" }),
            json!({ "name": "python" }),
        ),
        "typescript" | "ts" => (
            json!({ "display_name": "TypeScript", "language": "typescript", "name": "typescript" }),
            json!({ "name": "typescript" }),
        ),
        "javascript" | "js" => (
            json!({ "display_name": "JavaScript", "language": "javascript", "name": "javascript" }),
            json!({ "name": "javascript" }),
        ),
        "rust" | "rs" => (
            json!({ "display_name": "Rust", "language": "rust", "name": "rust" }),
            json!({ "name": "rust" }),
        ),
        "r" => (
            json!({ "display_name": "R", "language": "R", "name": "ir" }),
            json!({ "name": "R" }),
        ),
        "sql" => (
            json!({ "display_name": "SQL", "language": "sql", "name": "sql" }),
            json!({ "name": "sql" }),
        ),
        _ => (
            json!({ "display_name": raw, "language": raw, "name": raw.to_ascii_lowercase() }),
            json!({ "name": raw }),
        ),
    }
}

/// Build a valid nbformat 4.5 `.ipynb` JSON document with unique cell IDs, normalized `source`
/// line arrays, `kernelspec`, and optional `metadata.yi_console` properties.
pub fn build_notebook_json(
    cells_in: &[Value],
    kernel_lang: Option<&str>,
    yi_properties: Option<&Map<String, Value>>,
) -> Result<String> {
    let mut seen_ids = HashSet::new();
    let mut cells = Vec::with_capacity(cells_in.len());
    for c in cells_in {
        cells.push(normalize_single_cell(c, &mut seen_ids)?);
    }

    let (kernelspec, language_info) = kernelspec_for_lang(kernel_lang);
    let mut metadata = Map::new();
    metadata.insert("kernelspec".into(), kernelspec);
    metadata.insert("language_info".into(), language_info);
    if let Some(props) = yi_properties {
        let mut clean_props = Map::new();
        for (k, v) in props {
            if !v.is_null() {
                clean_props.insert(k.clone(), v.clone());
            }
        }
        if !clean_props.is_empty() {
            metadata.insert("yi_console".into(), Value::Object(clean_props));
        }
    }

    let root = json!({
        "cells": cells,
        "metadata": metadata,
        "nbformat": 4,
        "nbformat_minor": 5,
    });
    Ok(serde_json::to_string_pretty(&root)?)
}

/// Merge or replace `metadata.yi_console` properties on an `.ipynb` JSON string losslessly.
pub fn apply_notebook_properties(
    raw: &str,
    desired: &Map<String, Value>,
    full_replace: bool,
) -> Result<String> {
    let mut root = validate_notebook_json(raw)?;
    let obj = root.as_object_mut().unwrap();
    let meta = obj
        .entry("metadata".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    let meta_obj = meta.as_object_mut().unwrap();
    let mut yi_map = if full_replace {
        Map::new()
    } else {
        meta_obj
            .get("yi_console")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    for (k, v) in desired {
        if v.is_null() {
            yi_map.remove(k);
        } else {
            yi_map.insert(k.clone(), v.clone());
        }
    }
    if yi_map.is_empty() {
        meta_obj.remove("yi_console");
    } else {
        meta_obj.insert("yi_console".into(), Value::Object(yi_map));
    }
    Ok(serde_json::to_string_pretty(&root)?)
}

fn resolve_cell_target_index(cells: &[Value], op_obj: &Value) -> Result<usize> {
    if let Some(idx) = op_obj
        .get("cellIndex")
        .or_else(|| op_obj.get("index"))
        .and_then(Value::as_u64)
    {
        let i = idx as usize;
        if i >= cells.len() {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidNotebook",
                format!("cellIndex {i} out of bounds (notebook has {} cells)", cells.len()),
            ));
        }
        return Ok(i);
    }
    if let Some(cid) = op_obj
        .get("cellId")
        .or_else(|| op_obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(pos) = cells
            .iter()
            .position(|c| c.get("id").and_then(Value::as_str) == Some(cid))
        {
            return Ok(pos);
        }
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "notes.cellNotFound",
            format!("Cell with id '{cid}' not found"),
        ));
    }
    bail!(AppError::coded(
        error_codes::INVALID_PARAMS,
        "notes.invalidNotebook",
        "Specify either 'cellIndex' or 'cellId'",
    ));
}

fn collect_existing_cell_ids(cells: &[Value]) -> HashSet<String> {
    cells
        .iter()
        .filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn apply_one_cell_op(cells: &mut Vec<Value>, op_obj: &Value) -> Result<()> {
    let op = op_obj
        .get("op")
        .or_else(|| op_obj.get("operation"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    match op {
        "replace_cells" => {
            let Some(new_cells) = op_obj.get("cells").and_then(Value::as_array) else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidNotebook",
                    "replace_cells requires a 'cells' array",
                ));
            };
            let mut seen = HashSet::new();
            let mut built = Vec::with_capacity(new_cells.len());
            for c in new_cells {
                built.push(normalize_single_cell(c, &mut seen)?);
            }
            *cells = built;
        }
        "update_cell" => {
            let idx = resolve_cell_target_index(cells, op_obj)?;
            let Some(cell_obj) = cells[idx].as_object_mut() else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidNotebook",
                    "Target cell is not a JSON object",
                ));
            };
            if let Some(src_val) = op_obj.get("source").or_else(|| op_obj.get("content")) {
                let text = normalize_source_text(Some(src_val));
                cell_obj.insert("source".into(), to_nbformat_source_lines(&text));
            }
            if let Some(ct_raw) = op_obj
                .get("cell_type")
                .or_else(|| op_obj.get("cellType"))
                .and_then(Value::as_str)
            {
                let canonical = match ct_raw.trim().to_ascii_lowercase().as_str() {
                    "markdown" | "md" => "markdown",
                    "raw" => "raw",
                    "code" => "code",
                    other => bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.invalidNotebook",
                        format!("Unsupported notebook cell_type: {other}"),
                    )),
                };
                cell_obj.insert("cell_type".into(), Value::String(canonical.into()));
                if canonical == "code" {
                    cell_obj.remove("attachments");
                    cell_obj
                        .entry("execution_count".to_string())
                        .or_insert(Value::Null);
                    cell_obj
                        .entry("outputs".to_string())
                        .or_insert_with(|| Value::Array(Vec::new()));
                } else {
                    cell_obj.remove("execution_count");
                    cell_obj.remove("outputs");
                }
            }
            if let Some(meta_patch) = op_obj.get("metadata").and_then(Value::as_object) {
                let entry = cell_obj
                    .entry("metadata".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !entry.is_object() {
                    *entry = Value::Object(Map::new());
                }
                let m = entry.as_object_mut().unwrap();
                for (k, v) in meta_patch {
                    if v.is_null() {
                        m.remove(k);
                    } else {
                        m.insert(k.clone(), v.clone());
                    }
                }
            }
            let is_code_cell = cell_obj
                .get("cell_type")
                .and_then(Value::as_str)
                .is_some_and(|t| t == "code");
            if is_code_cell {
                if let Some(outputs) = op_obj.get("outputs").and_then(Value::as_array) {
                    cell_obj.insert("outputs".into(), Value::Array(outputs.clone()));
                }
                if let Some(ec) = op_obj
                    .get("execution_count")
                    .or_else(|| op_obj.get("executionCount"))
                {
                    cell_obj.insert("execution_count".into(), ec.clone());
                }
            }
        }
        "insert_cell" => {
            let mut seen = collect_existing_cell_ids(cells);
            let spec = op_obj.get("cell").filter(|v| v.is_object()).unwrap_or(op_obj);
            let built = normalize_single_cell(spec, &mut seen)?;
            let idx = op_obj
                .get("cellIndex")
                .or_else(|| op_obj.get("index"))
                .and_then(Value::as_u64)
                .map(|n| (n as usize).min(cells.len()))
                .unwrap_or(cells.len());
            cells.insert(idx, built);
        }
        "delete_cell" => {
            let idx = resolve_cell_target_index(cells, op_obj)?;
            cells.remove(idx);
        }
        "clear_outputs" => {
            let has_target = op_obj.get("cellIndex").is_some()
                || op_obj.get("index").is_some()
                || op_obj.get("cellId").is_some()
                || op_obj.get("id").is_some();
            if has_target {
                let idx = resolve_cell_target_index(cells, op_obj)?;
                if let Some(obj) = cells[idx].as_object_mut() {
                    if obj.get("cell_type").and_then(Value::as_str) == Some("code") {
                        obj.insert("outputs".into(), Value::Array(Vec::new()));
                        obj.insert("execution_count".into(), Value::Null);
                    }
                }
            } else {
                for cell in cells.iter_mut() {
                    if let Some(obj) = cell.as_object_mut() {
                        if obj.get("cell_type").and_then(Value::as_str) == Some("code") {
                            obj.insert("outputs".into(), Value::Array(Vec::new()));
                            obj.insert("execution_count".into(), Value::Null);
                        }
                    }
                }
            }
        }
        other => {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidNotebook",
                format!(
                    "Unsupported update_notebook op '{other}'. Use replace_cells, update_cell, insert_cell, delete_cell, or clear_outputs."
                ),
            ));
        }
    }
    Ok(())
}

/// Apply lossless cell-level operations (`replace_cells`, `update_cell`, `insert_cell`,
/// `delete_cell`, `clear_outputs`) and optional `properties` updates on an `.ipynb` JSON string.
pub fn apply_notebook_cell_ops(raw: &str, args: &Value) -> Result<String> {
    let mut root = validate_notebook_json(raw)?;
    let mut applied_any = false;

    {
        let cells = root["cells"].as_array_mut().unwrap();
        if let Some(ops) = args.get("ops").and_then(Value::as_array) {
            for op_obj in ops {
                apply_one_cell_op(cells, op_obj)?;
                applied_any = true;
            }
        } else if args.get("op").is_some() || args.get("operation").is_some() {
            apply_one_cell_op(cells, args)?;
            applied_any = true;
        } else if args.get("cells").is_some_and(Value::is_array) {
            let mut synthetic = args.clone();
            if let Some(obj) = synthetic.as_object_mut() {
                obj.insert("op".into(), json!("replace_cells"));
            }
            apply_one_cell_op(cells, &synthetic)?;
            applied_any = true;
        }
    }

    let mut out = serde_json::to_string_pretty(&root)?;
    if let Some(props) = args.get("properties").and_then(Value::as_object) {
        let replace = args["replaceProperties"].as_bool().unwrap_or(false);
        out = apply_notebook_properties(&out, props, replace)?;
        applied_any = true;
    }

    if !applied_any {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.nothingToSave",
            "Provide 'op'/'ops' (replace_cells, update_cell, insert_cell, delete_cell, clear_outputs), 'cells', or 'properties'",
        ));
    }
    Ok(out)
}

fn is_raster_image_mime(mime: &str) -> bool {
    let low = mime.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp" | "image/bmp"
    )
}

fn value_to_scannable_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) if arr.iter().all(Value::is_string) => normalize_source_text(Some(val)),
        _ => val.to_string(),
    }
}

/// Collect human-authored text from a notebook JSON value (cell sources, `metadata.yi_console`,
/// `cell.metadata`, plain-text outputs, all non-raster rich text/SVG/JSON/JS outputs, and
/// non-raster `cell.attachments`) for secret scanning while skipping binary raster bitmaps and
/// internal output placeholders.
pub fn collect_text_for_secret_check(root: &Value) -> String {
    let mut out = String::new();
    if let Some(yi) = root
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("yi_console"))
    {
        out.push_str(&yi.to_string());
        out.push('\n');
    }
    for (cell, is_v3) in collect_read_cells(root) {
        if let Some(cmeta) = cell.get("metadata").and_then(Value::as_object) {
            if !cmeta.is_empty() {
                let s = Value::Object(cmeta.clone()).to_string();
                let (short, _) = truncate_utf8(&s, 64 * 1024);
                out.push_str(&short);
                out.push('\n');
            }
        }
        let (_, src) = read_cell_type_and_source(cell, is_v3);
        if !src.is_empty() {
            out.push_str(&src);
            out.push('\n');
        }
        let plain = extract_cell_plain_outputs(cell, is_v3, 16 * 1024);
        if !plain.is_empty() {
            out.push_str(&plain);
            out.push('\n');
        }
        if let Some(outputs) = cell.get("outputs").and_then(Value::as_array) {
            for output in outputs {
                if let Some(data_obj) = output.get("data").and_then(Value::as_object) {
                    for (mime, val) in data_obj {
                        if is_raster_image_mime(mime)
                            || is_output_ref(val)
                            || is_history_stripped(val)
                        {
                            continue;
                        }
                        let raw_txt = value_to_scannable_text(val);
                        if !raw_txt.is_empty() {
                            let (short, _) = truncate_utf8(&raw_txt, 64 * 1024);
                            out.push_str(&short);
                            out.push('\n');
                        }
                    }
                }
            }
        }
        if let Some(attachments) = cell.get("attachments").and_then(Value::as_object) {
            for (att_name, bundle) in attachments {
                if !att_name.is_empty() {
                    out.push_str(att_name);
                    out.push('\n');
                }
                if let Some(mime_map) = bundle.as_object() {
                    for (mime, val) in mime_map {
                        if is_raster_image_mime(mime)
                            || is_output_ref(val)
                            || is_history_stripped(val)
                        {
                            continue;
                        }
                        let raw_txt = value_to_scannable_text(val);
                        if !raw_txt.is_empty() {
                            let (short, _) = truncate_utf8(&raw_txt, 64 * 1024);
                            out.push_str(&short);
                            out.push('\n');
                        }
                    }
                }
            }
        }
    }
    out
}

fn decode_base64_field(val: &Value) -> Result<Vec<u8>> {
    let joined = normalize_source_text(Some(val));
    let cleaned: String = joined.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidBase64",
            "Empty base64 image output",
        ));
    }
    base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|e| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidBase64",
                format!("Invalid base64 image output: {e}"),
            )
            .into()
        })
}

fn code_fence_for(source: &str, lang: &str) -> String {
    let fence = if source.contains("```") { "~~~~" } else { "```" };
    let body = source.trim_end_matches('\n');
    format!("{fence}{lang}\n{body}\n{fence}")
}

/// Convert an `.ipynb` notebook into clean Markdown, saving embedded raster image outputs
/// (`image/png`, `image/jpeg`, `image/gif`, `image/webp`) into the vault's attachment folder
/// via `save_image_asset` and embedding `![output](relPath)`.
/// Returns `(markdown_raw, resolved_title, saved_asset_rel_paths)`.
pub fn export_notebook_to_markdown(
    vault: &VaultConfig,
    raw: &str,
    source_rel_path: &str,
    title_override: Option<&str>,
) -> Result<(String, String, Vec<String>)> {
    let root: Value = serde_json::from_str(raw).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            format!("Invalid notebook JSON: {e}"),
        )
    })?;
    let cells = collect_read_cells(&root);
    let kernel_lang = extract_kernel_lang(&root).unwrap_or_default();
    let yi_props: Map<String, Value> = root
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("yi_console"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let file_name = source_rel_path.rsplit('/').next().unwrap_or(source_rel_path);
    let stem = strip_notebook_ext(file_name);

    let mut first_h1: Option<String> = None;
    let mut blocks: Vec<String> = Vec::new();
    let mut saved_assets: Vec<String> = Vec::new();

    for (ci, (cell, is_v3)) in cells.iter().enumerate() {
        let (cell_type, source) = read_cell_type_and_source(cell, *is_v3);
        match cell_type {
            "markdown" => {
                if first_h1.is_none() {
                    first_h1 = parse_outline(&source, 0)
                        .into_iter()
                        .find(|h| h.level == 1)
                        .map(|h| h.text);
                }
                let trimmed = source.trim_end();
                if !trimmed.is_empty() {
                    blocks.push(trimmed.to_string());
                }
            }
            "raw" => {
                let trimmed = source.trim_end();
                if !trimmed.is_empty() {
                    blocks.push(code_fence_for(trimmed, ""));
                }
            }
            "code" => {
                if !source.trim().is_empty() {
                    blocks.push(code_fence_for(&source, &kernel_lang));
                }
                if let Some(outputs) = cell.get("outputs").and_then(Value::as_array) {
                    for (oi, out) in outputs.iter().enumerate() {
                        let otype = out
                            .get("output_type")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let mut emitted_image = false;
                        if let Some(data_obj) = out.get("data").and_then(Value::as_object) {
                            for (mime, ext) in [
                                ("image/png", "png"),
                                ("image/jpeg", "jpg"),
                                ("image/gif", "gif"),
                                ("image/webp", "webp"),
                            ] {
                                if let Some(val) = data_obj.get(mime).filter(|v| !is_output_ref(v)) {
                                    if let Ok(bytes) = decode_base64_field(val) {
                                        if detect_image_mime(&bytes).is_some() {
                                            let fname = format!("{stem}-c{ci}-o{oi}.{ext}");
                                            let (rel_asset, _) =
                                                save_image_asset(vault, &fname, &bytes)?;
                                            blocks.push(format!("![output]({rel_asset})"));
                                            saved_assets.push(rel_asset);
                                            emitted_image = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if !emitted_image {
                                if let Some(md_val) =
                                    data_obj.get("text/markdown").filter(|v| !is_output_ref(v))
                                {
                                    let md = normalize_source_text(Some(md_val));
                                    if !md.trim().is_empty() {
                                        blocks.push(md.trim_end().to_string());
                                    }
                                } else if let Some(txt_val) =
                                    data_obj.get("text/plain").filter(|v| !is_output_ref(v))
                                {
                                    let txt = normalize_source_text(Some(txt_val));
                                    if !txt.trim().is_empty() {
                                        blocks.push(code_fence_for(&txt, "text"));
                                    }
                                }
                            }
                        } else if otype == "stream" {
                            if let Some(txt_val) = out.get("text").filter(|v| !is_output_ref(v)) {
                                let txt = normalize_source_text(Some(txt_val));
                                if !txt.trim().is_empty() {
                                    blocks.push(code_fence_for(&txt, "text"));
                                }
                            }
                        } else if otype == "error" || otype == "pyerr" {
                            let ename = out.get("ename").and_then(Value::as_str).unwrap_or("Error");
                            let evalue = out.get("evalue").and_then(Value::as_str).unwrap_or("");
                            blocks.push(code_fence_for(&format!("{ename}: {evalue}"), "text"));
                        } else if *is_v3 {
                            for (v3_key, ext) in [("png", "png"), ("jpeg", "jpg")] {
                                if let Some(val) = out.get(v3_key) {
                                    if let Ok(bytes) = decode_base64_field(val) {
                                        if detect_image_mime(&bytes).is_some() {
                                            let fname = format!("{stem}-c{ci}-o{oi}.{ext}");
                                            let (rel_asset, _) =
                                                save_image_asset(vault, &fname, &bytes)?;
                                            blocks.push(format!("![output]({rel_asset})"));
                                            saved_assets.push(rel_asset);
                                            emitted_image = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if !emitted_image {
                                if let Some(txt_val) = out.get("text") {
                                    let txt = normalize_source_text(Some(txt_val));
                                    if !txt.trim().is_empty() {
                                        blocks.push(code_fence_for(&txt, "text"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let resolved_title = title_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| prop_string(&yi_props, "title"))
        .or(first_h1)
        .unwrap_or_else(|| stem.to_string());

    let mut md_raw = if blocks.is_empty() {
        format!("# {resolved_title}\n")
    } else {
        format!("{}\n", blocks.join("\n\n"))
    };

    if !yi_props.is_empty() && validate_property_keys(&yi_props).is_ok() {
        let mut clean_props = Map::new();
        for (k, v) in &yi_props {
            if matches!(v, Value::String(_) | Value::Bool(_) | Value::Number(_) | Value::Array(_)) {
                clean_props.insert(k.clone(), v.clone());
            }
        }
        if !clean_props.is_empty() {
            md_raw = apply_properties(&md_raw, &clean_props, false);
        }
    }

    Ok((md_raw, resolved_title, saved_assets))
}

/// Produce a slim JSON summary of a notebook for LLM reading (`yi_notes` `get`).
/// Strips base64 images and huge rich outputs while marking `hasImageOutput: true` and
/// providing `(cellIndex, outputIndex, mime)` hints for `get_cell_image`.
pub fn summarize_notebook_for_mcp(raw: &str) -> Result<Value> {
    let root: Value = serde_json::from_str(raw).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            format!("Invalid notebook JSON: {e}"),
        )
    })?;
    let nbformat = root.get("nbformat").and_then(Value::as_u64).unwrap_or(4);
    let kernel_lang = extract_kernel_lang(&root);
    let yi_props = root
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("yi_console"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let read_cells = collect_read_cells(&root);
    let mut cells_out: Vec<Value> = Vec::with_capacity(read_cells.len());
    let mut all_image_outputs: Vec<Value> = Vec::new();

    for (ci, (cell, is_v3)) in read_cells.iter().enumerate() {
        let (cell_type, source) = read_cell_type_and_source(cell, *is_v3);
        let mut cell_summary = Map::new();
        cell_summary.insert("cellIndex".into(), json!(ci));
        if let Some(id) = cell.get("id").and_then(Value::as_str) {
            cell_summary.insert("id".into(), json!(id));
        }
        cell_summary.insert("cellType".into(), json!(cell_type));
        cell_summary.insert("source".into(), json!(source));

        if cell_type == "code" {
            if let Some(ec) = cell
                .get("execution_count")
                .or_else(|| cell.get("prompt_number"))
                .and_then(Value::as_i64)
            {
                cell_summary.insert("executionCount".into(), json!(ec));
            }
            let mut outputs_summary: Vec<Value> = Vec::new();
            let mut cell_images: Vec<Value> = Vec::new();

            if let Some(outputs) = cell.get("outputs").and_then(Value::as_array) {
                for (oi, out) in outputs.iter().enumerate() {
                    let otype = out
                        .get("output_type")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let mut osum = Map::new();
                    osum.insert("outputIndex".into(), json!(oi));
                    osum.insert("outputType".into(), json!(otype));

                    match otype {
                        "stream" => {
                            if let Some(name) = out.get("name").and_then(Value::as_str) {
                                osum.insert("name".into(), json!(name));
                            }
                            let txt = normalize_source_text(out.get("text"));
                            let (short, truncated) = truncate_utf8(&txt, MAX_MCP_TEXT_OUTPUT_BYTES);
                            osum.insert("text".into(), json!(short));
                            if truncated {
                                osum.insert("truncated".into(), json!(true));
                                osum.insert("totalBytes".into(), json!(txt.len()));
                            }
                        }
                        "error" | "pyerr" => {
                            if let Some(en) = out.get("ename").and_then(Value::as_str) {
                                osum.insert("ename".into(), json!(en));
                            }
                            if let Some(ev) = out.get("evalue").and_then(Value::as_str) {
                                osum.insert("evalue".into(), json!(ev));
                            }
                            let tb = normalize_source_text(out.get("traceback"));
                            if !tb.is_empty() {
                                let (short, truncated) = truncate_utf8(&tb, MAX_MCP_TEXT_OUTPUT_BYTES);
                                osum.insert("traceback".into(), json!(short));
                                if truncated {
                                    osum.insert("truncated".into(), json!(true));
                                }
                            }
                        }
                        _ => {
                            if let Some(data_obj) = out.get("data").and_then(Value::as_object) {
                                let mut mimes: Vec<String> = data_obj.keys().cloned().collect();
                                mimes.sort();
                                osum.insert("mimes".into(), json!(mimes));

                                for mime in [
                                    "image/png",
                                    "image/jpeg",
                                    "image/gif",
                                    "image/webp",
                                ] {
                                    if let Some(val) = data_obj.get(mime) {
                                        let bytes = value_bytes_and_sha(val).map(|(b, _)| b).unwrap_or(0);
                                        let img_hint = json!({
                                            "cellIndex": ci,
                                            "outputIndex": oi,
                                            "mime": mime,
                                            "bytes": bytes,
                                        });
                                        cell_images.push(img_hint.clone());
                                        all_image_outputs.push(img_hint);
                                    }
                                }

                                for text_mime in ["text/plain", "text/markdown", "text/latex"] {
                                    if let Some(val) =
                                        data_obj.get(text_mime).filter(|v| !is_output_ref(v))
                                    {
                                        let txt = normalize_source_text(Some(val));
                                        let (short, truncated) =
                                            truncate_utf8(&txt, MAX_MCP_TEXT_OUTPUT_BYTES);
                                        osum.insert(text_mime.into(), json!(short));
                                        if truncated {
                                            osum.insert("truncated".into(), json!(true));
                                        }
                                    }
                                }
                                for (mime, val) in data_obj {
                                    if matches!(
                                        mime.as_str(),
                                        "text/plain"
                                            | "text/markdown"
                                            | "text/latex"
                                            | "image/png"
                                            | "image/jpeg"
                                            | "image/gif"
                                            | "image/webp"
                                    ) {
                                        continue;
                                    }
                                    if let Ok((bytes, _)) = value_bytes_and_sha(val) {
                                        if bytes <= MAX_MCP_RICH_INLINE_BYTES
                                            && !mime.starts_with("image/")
                                        {
                                            osum.insert(mime.clone(), val.clone());
                                        }
                                    }
                                }
                            } else if *is_v3 {
                                for (k, mime) in [("png", "image/png"), ("jpeg", "image/jpeg")] {
                                    if let Some(val) = out.get(k) {
                                        let bytes = value_bytes_and_sha(val).map(|(b, _)| b).unwrap_or(0);
                                        let img_hint = json!({
                                            "cellIndex": ci,
                                            "outputIndex": oi,
                                            "mime": mime,
                                            "bytes": bytes,
                                        });
                                        cell_images.push(img_hint.clone());
                                        all_image_outputs.push(img_hint);
                                    }
                                }
                                if let Some(val) = out.get("text") {
                                    let txt = normalize_source_text(Some(val));
                                    let (short, _) = truncate_utf8(&txt, MAX_MCP_TEXT_OUTPUT_BYTES);
                                    osum.insert("text/plain".into(), json!(short));
                                }
                            }
                        }
                    }
                    outputs_summary.push(Value::Object(osum));
                }
            }

            if !outputs_summary.is_empty() {
                cell_summary.insert("outputs".into(), Value::Array(outputs_summary));
            }
            if !cell_images.is_empty() {
                cell_summary.insert("hasImageOutput".into(), json!(true));
                cell_summary.insert("imageOutputs".into(), Value::Array(cell_images));
            }
        }

        cells_out.push(Value::Object(cell_summary));
    }

    Ok(json!({
        "nbformat": nbformat,
        "kernelLang": kernel_lang,
        "cellCount": cells_out.len(),
        "properties": yi_props,
        "cells": cells_out,
        "imageOutputs": all_image_outputs,
    }))
}

/// Extract a decoded raster image (`image/png|jpeg|gif|webp`) from `(cell_index, output_index)`
/// of an `.ipynb` notebook, validating magic header bytes.
pub fn extract_cell_image(
    raw: &str,
    cell_index: usize,
    output_index: usize,
    mime_hint: Option<&str>,
) -> Result<(Vec<u8>, String)> {
    let root: Value = serde_json::from_str(raw).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidNotebook",
            format!("Invalid notebook JSON: {e}"),
        )
    })?;
    let cells = collect_read_cells(&root);
    let Some((cell, is_v3)) = cells.get(cell_index) else {
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "notes.cellNotFound",
            format!("Cell index {cell_index} out of bounds (notebook has {} cells)", cells.len()),
        ));
    };
    let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "notes.outputNotFound",
            format!("Cell #{cell_index} has no outputs"),
        ));
    };
    let Some(output) = outputs.get(output_index) else {
        bail!(AppError::coded(
            error_codes::NOT_FOUND,
            "notes.outputNotFound",
            format!(
                "Output index {output_index} out of bounds (cell #{cell_index} has {} outputs)",
                outputs.len()
            ),
        ));
    };

    let mut candidate_mimes: Vec<&str> = Vec::new();
    if let Some(hint) = mime_hint.map(str::trim).filter(|s| !s.is_empty()) {
        candidate_mimes.push(hint);
    }
    for m in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
        if !candidate_mimes.contains(&m) {
            candidate_mimes.push(m);
        }
    }

    if let Some(data_obj) = output.get("data").and_then(Value::as_object) {
        for mime in candidate_mimes {
            if let Some(val) = data_obj.get(mime) {
                let bytes = decode_base64_field(val)?;
                let Some((detected_mime, _)) = detect_image_mime(&bytes) else {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.unsupportedImage",
                        format!("Output data for '{mime}' is not a valid PNG/JPEG/GIF/WebP image"),
                    ));
                };
                return Ok((bytes, detected_mime.to_string()));
            }
        }
    } else if *is_v3 {
        for key in ["png", "jpeg"] {
            if let Some(val) = output.get(key) {
                let bytes = decode_base64_field(val)?;
                if let Some((detected_mime, _)) = detect_image_mime(&bytes) {
                    return Ok((bytes, detected_mime.to_string()));
                }
            }
        }
    }

    bail!(AppError::coded(
        error_codes::NOT_FOUND,
        "notes.outputNotFound",
        format!("No supported raster image output found at cell #{cell_index} output #{output_index}"),
    ));
}
