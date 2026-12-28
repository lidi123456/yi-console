use super::{HISTORY_STRIPPED_KEY, MAX_NOTEBOOK_INDEX_BYTES, OUTPUT_REF_KEY};
use crate::markdown::{
    count_checks, make_etag, make_excerpt, normalize_priority, normalize_status, parse_inline_tags,
    parse_outline, parse_wikilinks, prop_bool, prop_string, prop_tags, sha256_hex,
};
use crate::types::{NoteMeta, OutlinkRef, OutlineHeading};
use crate::vault::{meta_mtime_ms, nfc_lower, IndexedNote};
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::time::UNIX_EPOCH;
use yi_proto::{error_codes, AppError};

const MAX_CELL_OUTPUT_INDEX_BYTES: usize = 2 * 1024;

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

pub(super) fn generate_cell_id(seen: &mut HashSet<String>) -> String {
    loop {
        let raw = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("cell-{}", &raw[..8]);
        if seen.insert(id.clone()) {
            return id;
        }
    }
}

pub(super) fn safe_mime_key(mime: &str) -> String {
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

pub(super) fn stream_ref_spec(ci: usize, oi: usize, out_obj: &Map<String, Value>) -> (String, String) {
    let stream_name = out_obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("stdout");
    let kind = format!("stream/{stream_name}");
    let id = format!("c{ci}-o{oi}-{}", safe_mime_key(&kind));
    (id, kind)
}

pub(super) fn traceback_ref_spec(ci: usize, oi: usize) -> (String, String) {
    let kind = "error/traceback".to_string();
    let id = format!("c{ci}-o{oi}-{}", safe_mime_key(&kind));
    (id, kind)
}

pub(super) fn is_output_ref(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|m| m.contains_key(OUTPUT_REF_KEY))
}

pub(super) fn is_history_stripped(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|m| m.contains_key(HISTORY_STRIPPED_KEY))
}

pub(super) fn format_human_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KiB", (bytes + 1023) / 1024)
    } else {
        format!("{bytes} B")
    }
}

pub(super) fn extract_output_ref(val: &Value) -> Option<(String, String)> {
    let obj = val.as_object()?;
    let inner = obj.get(OUTPUT_REF_KEY)?.as_object()?;
    let id = inner.get("id")?.as_str()?.trim();
    let sha = inner.get("sha256")?.as_str()?.trim();
    if id.is_empty() || sha.is_empty() {
        return None;
    }
    Some((id.to_string(), sha.to_string()))
}

pub(super) fn value_bytes_and_sha(val: &Value) -> Result<(usize, String)> {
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
pub(super) fn collect_read_cells<'a>(root: &'a Value) -> Vec<(&'a Value, bool)> {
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

pub(super) fn read_cell_type_and_source(cell: &Value, is_v3: bool) -> (&str, String) {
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

pub(super) fn extract_kernel_lang(root: &Value) -> Option<String> {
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

pub(super) fn truncate_utf8(src: &str, max_bytes: usize) -> (String, bool) {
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
pub(super) fn extract_cell_plain_outputs(cell: &Value, is_v3: bool, max_bytes: usize) -> String {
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

/// Extract `(cell_type, source_text, plain_outputs_prefix)` for every nbformat v3/v4 cell
/// using the exact same plain-text output filter as `index_notebook_from_raw` (never base64 or HTML blobs).
pub fn extract_notebook_search_cells(raw: &str) -> Vec<(String, String, String)> {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let cells = collect_read_cells(&root);
    let mut out = Vec::with_capacity(cells.len());
    for (cell, is_v3) in cells {
        let (cell_type, source) = read_cell_type_and_source(cell, is_v3);
        let plain_out = if cell_type == "code" {
            extract_cell_plain_outputs(cell, is_v3, MAX_CELL_OUTPUT_INDEX_BYTES)
        } else {
            String::new()
        };
        out.push((cell_type.to_string(), source, plain_out));
    }
    out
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
            aliases: Vec::new(),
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
            blocks: Vec::new(),
            outlinks: Vec::new(),
            outlink_contexts: Vec::new(),
            external_links: Vec::new(),
            attachments: Vec::new(),
            frontmatter_lines: 0,
            body_lower: String::new(),
            title_lower: nfc_lower(&title),
            aliases_lower: Vec::new(),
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
        aliases: crate::markdown::prop_aliases(&yi_props),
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

    let aliases_lower = meta.aliases.iter().map(|a| nfc_lower(a)).collect();
    let outlink_contexts = outlinks
        .iter()
        .map(|l| (l.raw.clone(), l.raw.clone()))
        .collect();
    IndexedNote {
        meta,
        properties: yi_props,
        outline,
        blocks: Vec::new(),
        outlinks,
        outlink_contexts,
        external_links: Vec::new(),
        attachments: Vec::new(),
        frontmatter_lines: 0,
        body_lower: nfc_lower(&body_buf),
        title_lower: nfc_lower(&title),
        aliases_lower,
        raw_len: size_bytes,
        mtime_ms: updated_at,
    }
}
