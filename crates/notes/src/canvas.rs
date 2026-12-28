//! JSON Canvas 1.0 (`.canvas`) lossless parser, validator, structural patcher,
//! full-text/link/graph indexer, rename link rewriter, and cycle detector.
//!
//! Strictly adheres to the open JSON Canvas Spec 1.0 (<https://jsoncanvas.org/spec/1.0/>):
//! preserves all unknown top-level, node, and edge fields losslessly across reads, patches,
//! and rename rewrites.

use crate::markdown::{
    count_checks, make_etag, parse_external_links, parse_inline_tags, parse_outline,
    parse_wikilinks_with_contexts, rewrite_all_links, rewrite_all_links_for_move,
};
use crate::types::{ExternalLinkRef, NoteMeta, OutlinkRef, OutlineHeading};
use crate::vault::{
    is_note_file_name, is_supported_media_ext, meta_mtime_ms, nfc_lower, IndexedNote, VaultIndex,
};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::time::UNIX_EPOCH;
use yi_proto::{error_codes, AppError};

/// Maximum file size for `.canvas` documents (5 MiB).
pub const MAX_CANVAS_BYTES: usize = 5 * 1024 * 1024;
/// Maximum number of nodes permitted in a single `.canvas` file.
pub const MAX_CANVAS_NODES: usize = 2000;
/// Maximum number of edges permitted in a single `.canvas` file.
pub const MAX_CANVAS_EDGES: usize = 4000;

/// Return true if a filename or relative path ends with `.canvas` (ASCII case-insensitive).
pub fn is_canvas_path(path: &str) -> bool {
    path.trim().to_ascii_lowercase().ends_with(".canvas")
}

/// Strip a trailing `.canvas` suffix (ASCII case-insensitive).
pub fn strip_canvas_ext(path: &str) -> &str {
    let b = path.as_bytes();
    if b.len() >= 7 && b[b.len() - 7..].eq_ignore_ascii_case(b".canvas") {
        &path[..b.len() - 7]
    } else {
        path
    }
}

/// Lexically normalize a JSON Canvas `file` node path: converts `\` to `/`, collapses `.` and `..`,
/// and rejects NUL bytes, absolute/drive paths, or `..` segments that escape the vault root.
pub fn normalize_canvas_file_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(invalid_canvas("Canvas file node contains empty or NUL path"));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(invalid_canvas(format!(
            "Canvas file path must be vault-relative, not absolute: '{trimmed}'"
        )));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(invalid_canvas(format!(
            "Canvas file path must not contain a drive prefix: '{trimmed}'"
        )));
    }
    let unified = trimmed.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in unified.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.pop().is_none() {
                return Err(invalid_canvas(format!(
                    "Canvas file path escapes vault root: '{trimmed}'"
                )));
            }
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(invalid_canvas(format!(
            "Canvas file path resolves to empty path: '{trimmed}'"
        )));
    }
    Ok(parts.join("/"))
}

/// Canonical empty JSON Canvas 1.0 starter document.
pub fn default_canvas_json() -> String {
    "{\n  \"nodes\": [],\n  \"edges\": []\n}\n".to_string()
}

fn gen_canvas_id(existing: &HashSet<String>) -> String {
    loop {
        let candidate = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        if !existing.contains(&candidate) {
            return candidate;
        }
    }
}

fn invalid_canvas(msg: impl Into<String>) -> anyhow::Error {
    AppError::coded(error_codes::INVALID_PARAMS, "notes.invalidCanvas", msg.into()).into()
}

fn validate_finite_num(obj: &Map<String, Value>, key: &str, must_be_positive: bool) -> Result<()> {
    let Some(v) = obj.get(key) else {
        return Err(invalid_canvas(format!("Canvas node missing numeric field '{key}'")));
    };
    let Some(n) = v.as_f64() else {
        return Err(invalid_canvas(format!("Canvas node field '{key}' must be a number")));
    };
    if !n.is_finite() || (must_be_positive && n <= 0.0) {
        return Err(invalid_canvas(format!(
            "Canvas node field '{key}' must be a finite{} number",
            if must_be_positive { " positive" } else { "" }
        )));
    }
    Ok(())
}

fn validate_node_object(obj: &Map<String, Value>, seen_ids: &mut HashSet<String>) -> Result<String> {
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid_canvas("Canvas node missing non-empty string 'id'"))?
        .to_string();
    if !seen_ids.insert(id.clone()) {
        return Err(invalid_canvas(format!("Duplicate canvas node id: {id}")));
    }
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_canvas(format!("Canvas node '{id}' missing string 'type'")))?;
    if !matches!(kind, "text" | "file" | "link" | "group") {
        return Err(invalid_canvas(format!(
            "Canvas node '{id}' has unsupported type '{kind}'"
        )));
    }
    validate_finite_num(obj, "x", false)?;
    validate_finite_num(obj, "y", false)?;
    validate_finite_num(obj, "width", true)?;
    validate_finite_num(obj, "height", true)?;

    match kind {
        "text" => {
            if let Some(tv) = obj.get("text") {
                if !tv.is_string() {
                    return Err(invalid_canvas(format!(
                        "Canvas text node '{id}' field 'text' must be a string"
                    )));
                }
            }
        }
        "file" => {
            let f = obj
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    invalid_canvas(format!(
                        "Canvas file node '{id}' missing non-empty string 'file'"
                    ))
                })?;
            let _ = normalize_canvas_file_path(f)?;
            if let Some(sub) = obj.get("subpath") {
                if !sub.is_string() {
                    return Err(invalid_canvas(format!(
                        "Canvas file node '{id}' field 'subpath' must be a string"
                    )));
                }
            }
        }
        "link" => {
            if let Some(uv) = obj.get("url") {
                if !uv.is_string() {
                    return Err(invalid_canvas(format!(
                        "Canvas link node '{id}' field 'url' must be a string"
                    )));
                }
            }
        }
        "group" => {
            if let Some(lv) = obj.get("label") {
                if !lv.is_string() {
                    return Err(invalid_canvas(format!(
                        "Canvas group node '{id}' field 'label' must be a string"
                    )));
                }
            }
        }
        _ => {}
    }
    Ok(id)
}

fn validate_edge_object(obj: &Map<String, Value>, seen_edge_ids: &mut HashSet<String>) -> Result<()> {
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid_canvas("Canvas edge missing non-empty string 'id'"))?
        .to_string();
    if !seen_edge_ids.insert(id.clone()) {
        return Err(invalid_canvas(format!("Duplicate canvas edge id: {id}")));
    }
    for key in ["fromNode", "toNode"] {
        let v = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if v.is_none() {
            return Err(invalid_canvas(format!(
                "Canvas edge '{id}' missing non-empty string '{key}'"
            )));
        }
    }
    for side_key in ["fromSide", "toSide"] {
        if let Some(sv) = obj.get(side_key) {
            let Some(s) = sv.as_str() else {
                return Err(invalid_canvas(format!(
                    "Canvas edge '{id}' field '{side_key}' must be a string"
                )));
            };
            if !matches!(s, "top" | "right" | "bottom" | "left") {
                return Err(invalid_canvas(format!(
                    "Canvas edge '{id}' has invalid '{side_key}': {s}"
                )));
            }
        }
    }
    for end_key in ["fromEnd", "toEnd"] {
        if let Some(ev) = obj.get(end_key) {
            let Some(s) = ev.as_str() else {
                return Err(invalid_canvas(format!(
                    "Canvas edge '{id}' field '{end_key}' must be a string"
                )));
            };
            if !matches!(s, "none" | "arrow") {
                return Err(invalid_canvas(format!(
                    "Canvas edge '{id}' has invalid '{end_key}': {s}"
                )));
            }
        }
    }
    Ok(())
}

/// Losslessly validate a JSON Canvas 1.0 payload (preserving all unknown top-level, node, and edge keys)
/// and return normalized pretty-printed JSON.
pub fn validate_and_normalize_canvas(raw: &str) -> Result<String> {
    if raw.len() > MAX_CANVAS_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.tooLarge",
            "Canvas exceeds 5 MiB size limit",
        ));
    }
    let mut val: Value = serde_json::from_str(raw)
        .map_err(|e| invalid_canvas(format!("Invalid canvas JSON: {e}")))?;
    let Some(obj) = val.as_object_mut() else {
        return Err(invalid_canvas("Canvas root must be a JSON object"));
    };

    if !obj.contains_key("nodes") {
        obj.insert("nodes".into(), Value::Array(Vec::new()));
    }
    if !obj.contains_key("edges") {
        obj.insert("edges".into(), Value::Array(Vec::new()));
    }

    let mut node_ids = HashSet::new();
    {
        let Some(nodes) = obj.get("nodes").and_then(Value::as_array) else {
            return Err(invalid_canvas("Canvas 'nodes' field must be an array"));
        };
        if nodes.len() > MAX_CANVAS_NODES {
            return Err(invalid_canvas(format!(
                "Canvas exceeds maximum of {MAX_CANVAS_NODES} nodes"
            )));
        }
        for n in nodes {
            let Some(nobj) = n.as_object() else {
                return Err(invalid_canvas("Every canvas node must be a JSON object"));
            };
            validate_node_object(nobj, &mut node_ids)?;
        }
    }

    let mut edge_ids = HashSet::new();
    {
        let Some(edges) = obj.get("edges").and_then(Value::as_array) else {
            return Err(invalid_canvas("Canvas 'edges' field must be an array"));
        };
        if edges.len() > MAX_CANVAS_EDGES {
            return Err(invalid_canvas(format!(
                "Canvas exceeds maximum of {MAX_CANVAS_EDGES} edges"
            )));
        }
        for e in edges {
            let Some(eobj) = e.as_object() else {
                return Err(invalid_canvas("Every canvas edge must be a JSON object"));
            };
            validate_edge_object(eobj, &mut edge_ids)?;
        }
    }

    let mut pretty = serde_json::to_string_pretty(&val)?;
    pretty.push('\n');
    if pretty.len() > MAX_CANVAS_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.tooLarge",
            "Canvas exceeds 5 MiB size limit",
        ));
    }
    Ok(pretty)
}

/// Build a valid JSON Canvas 1.0 document from caller-supplied `nodes` and `edges` arrays
/// (auto-assigning unique IDs and sensible default coordinates/sizes when omitted).
pub fn build_canvas_json(nodes_in: &[Value], edges_in: &[Value]) -> Result<String> {
    let mut seen_nodes = HashSet::new();
    let mut nodes_out = Vec::with_capacity(nodes_in.len());
    for (idx, item) in nodes_in.iter().enumerate() {
        let Some(mut obj) = item.as_object().cloned() else {
            return Err(invalid_canvas("Each canvas node must be an object"));
        };
        if obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let id = gen_canvas_id(&seen_nodes);
            obj.insert("id".into(), Value::String(id));
        }
        if !obj.contains_key("type") {
            let inferred = if obj.contains_key("file") {
                "file"
            } else if obj.contains_key("url") {
                "link"
            } else if obj.contains_key("label") && !obj.contains_key("text") {
                "group"
            } else {
                "text"
            };
            obj.insert("type".into(), Value::String(inferred.into()));
        }
        let col = (idx % 3) as f64;
        let row = (idx / 3) as f64;
        if !obj.contains_key("x") {
            obj.insert("x".into(), json!(col * 360.0));
        }
        if !obj.contains_key("y") {
            obj.insert("y".into(), json!(row * 240.0));
        }
        let is_group = obj.get("type").and_then(Value::as_str) == Some("group");
        if !obj.contains_key("width") {
            obj.insert("width".into(), json!(if is_group { 600 } else { 300 }));
        }
        if !obj.contains_key("height") {
            obj.insert("height".into(), json!(if is_group { 400 } else { 180 }));
        }
        if obj.get("type").and_then(Value::as_str) == Some("text") && !obj.contains_key("text") {
            obj.insert("text".into(), Value::String(String::new()));
        }
        validate_node_object(&obj, &mut seen_nodes)?;
        nodes_out.push(Value::Object(obj));
    }

    let mut seen_edges = HashSet::new();
    let mut edges_out = Vec::with_capacity(edges_in.len());
    for item in edges_in {
        let Some(mut obj) = item.as_object().cloned() else {
            return Err(invalid_canvas("Each canvas edge must be an object"));
        };
        if obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let id = gen_canvas_id(&seen_edges);
            obj.insert("id".into(), Value::String(id));
        }
        validate_edge_object(&obj, &mut seen_edges)?;
        let from_id = obj.get("fromNode").and_then(Value::as_str).unwrap_or("");
        let to_id = obj.get("toNode").and_then(Value::as_str).unwrap_or("");
        if !seen_nodes.contains(from_id) || !seen_nodes.contains(to_id) {
            return Err(invalid_canvas(format!(
                "Canvas edge references unknown node ('{from_id}' -> '{to_id}')"
            )));
        }
        edges_out.push(Value::Object(obj));
    }

    let root = json!({
        "nodes": nodes_out,
        "edges": edges_out,
    });
    validate_and_normalize_canvas(&serde_json::to_string(&root)?)
}

#[derive(Debug, Clone, Default)]
pub struct CanvasPatchStats {
    pub added_nodes: usize,
    pub updated_nodes: usize,
    pub removed_nodes: usize,
    pub added_edges: usize,
    pub updated_edges: usize,
    pub removed_edges: usize,
    pub total_nodes: usize,
    pub total_edges: usize,
}

/// Losslessly patch a JSON Canvas 1.0 document (`addNodes`, `updateNodes`, `removeNodes`,
/// `addEdges`, `updateEdges`, `removeEdges`), preserving all unknown keys.
pub fn apply_canvas_patch(raw: &str, patch: &Value) -> Result<(String, CanvasPatchStats)> {
    let mut doc: Value = serde_json::from_str(raw)
        .map_err(|e| invalid_canvas(format!("Invalid canvas JSON: {e}")))?;
    let Some(root) = doc.as_object_mut() else {
        return Err(invalid_canvas("Canvas root must be a JSON object"));
    };
    if !root.contains_key("nodes") {
        root.insert("nodes".into(), Value::Array(Vec::new()));
    }
    if !root.contains_key("edges") {
        root.insert("edges".into(), Value::Array(Vec::new()));
    }

    let mut nodes: Vec<Value> = root
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| invalid_canvas("Canvas 'nodes' field must be an array"))?;
    let mut edges: Vec<Value> = root
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| invalid_canvas("Canvas 'edges' field must be an array"))?;

    let mut stats = CanvasPatchStats::default();

    // 1. Remove nodes (and cascade-remove dangling edges)
    if let Some(rm_nodes) = patch.get("removeNodes").and_then(Value::as_array) {
        let rm_set: HashSet<&str> = rm_nodes.iter().filter_map(Value::as_str).collect();
        if !rm_set.is_empty() {
            let before_n = nodes.len();
            nodes.retain(|n| {
                n.get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !rm_set.contains(id))
            });
            stats.removed_nodes = before_n.saturating_sub(nodes.len());

            let before_e = edges.len();
            edges.retain(|e| {
                let f = e.get("fromNode").and_then(Value::as_str).unwrap_or("");
                let t = e.get("toNode").and_then(Value::as_str).unwrap_or("");
                !rm_set.contains(f) && !rm_set.contains(t)
            });
            stats.removed_edges += before_e.saturating_sub(edges.len());
        }
    }

    // 2. Remove edges
    if let Some(rm_edges) = patch.get("removeEdges").and_then(Value::as_array) {
        let rm_set: HashSet<&str> = rm_edges.iter().filter_map(Value::as_str).collect();
        if !rm_set.is_empty() {
            let before_e = edges.len();
            edges.retain(|e| {
                e.get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !rm_set.contains(id))
            });
            stats.removed_edges += before_e.saturating_sub(edges.len());
        }
    }

    // 3. Update existing nodes losslessly
    if let Some(upd_nodes) = patch.get("updateNodes").and_then(Value::as_array) {
        for item in upd_nodes {
            let Some(pobj) = item.as_object() else {
                return Err(invalid_canvas("updateNodes items must be JSON objects"));
            };
            let id = pobj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid_canvas("updateNodes item missing 'id'"))?;
            let Some(target) = nodes
                .iter_mut()
                .find(|n| n.get("id").and_then(Value::as_str) == Some(id))
                .and_then(Value::as_object_mut)
            else {
                return Err(invalid_canvas(format!("Canvas node not found: {id}")));
            };
            for (k, v) in pobj {
                if k == "id" {
                    continue;
                }
                if v.is_null() {
                    target.remove(k);
                } else {
                    target.insert(k.clone(), v.clone());
                }
            }
            stats.updated_nodes += 1;
        }
    }

    // 4. Add new nodes
    let mut existing_node_ids: HashSet<String> = nodes
        .iter()
        .filter_map(|n| n.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if let Some(add_nodes) = patch.get("addNodes").and_then(Value::as_array) {
        for (i, item) in add_nodes.iter().enumerate() {
            let Some(mut obj) = item.as_object().cloned() else {
                return Err(invalid_canvas("addNodes items must be JSON objects"));
            };
            if obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                let id = gen_canvas_id(&existing_node_ids);
                obj.insert("id".into(), Value::String(id));
            }
            if !obj.contains_key("type") {
                let inferred = if obj.contains_key("file") {
                    "file"
                } else if obj.contains_key("url") {
                    "link"
                } else if obj.contains_key("label") && !obj.contains_key("text") {
                    "group"
                } else {
                    "text"
                };
                obj.insert("type".into(), Value::String(inferred.into()));
            }
            let base = (nodes.len() + i) as f64;
            if !obj.contains_key("x") {
                obj.insert("x".into(), json!((base % 3.0) * 360.0));
            }
            if !obj.contains_key("y") {
                obj.insert("y".into(), json!((base / 3.0).floor() * 240.0));
            }
            let is_group = obj.get("type").and_then(Value::as_str) == Some("group");
            if !obj.contains_key("width") {
                obj.insert("width".into(), json!(if is_group { 600 } else { 300 }));
            }
            if !obj.contains_key("height") {
                obj.insert("height".into(), json!(if is_group { 400 } else { 180 }));
            }
            if obj.get("type").and_then(Value::as_str) == Some("text") && !obj.contains_key("text")
            {
                obj.insert("text".into(), Value::String(String::new()));
            }
            let new_id = obj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if existing_node_ids.contains(&new_id) {
                return Err(invalid_canvas(format!("Duplicate canvas node id: {new_id}")));
            }
            existing_node_ids.insert(new_id);
            nodes.push(Value::Object(obj));
            stats.added_nodes += 1;
        }
    }

    // 5. Update existing edges losslessly
    if let Some(upd_edges) = patch.get("updateEdges").and_then(Value::as_array) {
        for item in upd_edges {
            let Some(pobj) = item.as_object() else {
                return Err(invalid_canvas("updateEdges items must be JSON objects"));
            };
            let id = pobj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid_canvas("updateEdges item missing 'id'"))?;
            let Some(target) = edges
                .iter_mut()
                .find(|e| e.get("id").and_then(Value::as_str) == Some(id))
                .and_then(Value::as_object_mut)
            else {
                return Err(invalid_canvas(format!("Canvas edge not found: {id}")));
            };
            for (k, v) in pobj {
                if k == "id" {
                    continue;
                }
                if v.is_null() {
                    target.remove(k);
                } else {
                    target.insert(k.clone(), v.clone());
                }
            }
            stats.updated_edges += 1;
        }
    }

    // 6. Add new edges (validating endpoints exist)
    let mut existing_edge_ids: HashSet<String> = edges
        .iter()
        .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if let Some(add_edges) = patch.get("addEdges").and_then(Value::as_array) {
        for item in add_edges {
            let Some(mut obj) = item.as_object().cloned() else {
                return Err(invalid_canvas("addEdges items must be JSON objects"));
            };
            if obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                let id = gen_canvas_id(&existing_edge_ids);
                obj.insert("id".into(), Value::String(id));
            }
            let from_id = obj.get("fromNode").and_then(Value::as_str).unwrap_or("");
            let to_id = obj.get("toNode").and_then(Value::as_str).unwrap_or("");
            if !existing_node_ids.contains(from_id) || !existing_node_ids.contains(to_id) {
                return Err(invalid_canvas(format!(
                    "Canvas edge references unknown node ('{from_id}' -> '{to_id}')"
                )));
            }
            let eid = obj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            existing_edge_ids.insert(eid);
            edges.push(Value::Object(obj));
            stats.added_edges += 1;
        }
    }

    stats.total_nodes = nodes.len();
    stats.total_edges = edges.len();
    root.insert("nodes".into(), Value::Array(nodes));
    root.insert("edges".into(), Value::Array(edges));
    let normalized = validate_and_normalize_canvas(&serde_json::to_string(&doc)?)?;
    Ok((normalized, stats))
}

/// Extract searchable 1-based text lines from a JSON Canvas 1.0 file (group labels, text card lines,
/// file references, link URLs, and edge labels) for FTS5 and Search Pro line highlighting.
pub fn extract_canvas_search_lines(raw: &str) -> Vec<(usize, String)> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut ln = 0usize;
    if let Some(nodes) = val.get("nodes").and_then(Value::as_array) {
        for node in nodes {
            let kind = node.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "group" => {
                    if let Some(lbl) = node.get("label").and_then(Value::as_str).map(str::trim) {
                        if !lbl.is_empty() {
                            ln += 1;
                            out.push((ln, lbl.to_string()));
                        }
                    }
                }
                "text" => {
                    if let Some(txt) = node.get("text").and_then(Value::as_str) {
                        for line in txt.lines() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                ln += 1;
                                out.push((ln, trimmed.to_string()));
                            }
                        }
                    }
                }
                "file" => {
                    if let Some(fp) = node.get("file").and_then(Value::as_str).map(str::trim) {
                        if !fp.is_empty() {
                            let sub = node
                                .get("subpath")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            ln += 1;
                            out.push((ln, format!("{fp}{sub}")));
                        }
                    }
                }
                "link" => {
                    if let Some(url) = node.get("url").and_then(Value::as_str).map(str::trim) {
                        if !url.is_empty() {
                            ln += 1;
                            out.push((ln, url.to_string()));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(edges) = val.get("edges").and_then(Value::as_array) {
        for edge in edges {
            if let Some(lbl) = edge.get("label").and_then(Value::as_str).map(str::trim) {
                if !lbl.is_empty() {
                    ln += 1;
                    out.push((ln, lbl.to_string()));
                }
            }
        }
    }
    out
}

/// Extract normalized referenced paths from `file` nodes in a raw JSON Canvas string.
pub fn extract_canvas_file_targets(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(nodes) = val.get("nodes").and_then(Value::as_array) {
        for node in nodes {
            if node.get("type").and_then(Value::as_str) == Some("file") {
                if let Some(fp) = node.get("file").and_then(Value::as_str).map(str::trim) {
                    if let Ok(norm) = normalize_canvas_file_path(fp) {
                        out.push(norm);
                    }
                }
            }
        }
    }
    out
}

/// Detect whether saving `canvas_path` with `proposed_raw` would introduce a `.canvas` -> `.canvas`
/// nesting cycle across `idx`. Returns `Some(cycle_chain)` if cyclic, `None` if acyclic.
pub fn detect_canvas_cycle(
    idx: &VaultIndex,
    canvas_path: &str,
    proposed_raw: &str,
) -> Option<Vec<String>> {
    let start = nfc_lower(canvas_path);
    let direct_targets: Vec<String> = extract_canvas_file_targets(proposed_raw)
        .into_iter()
        .filter(|p| is_canvas_path(p))
        .map(|p| idx.resolve_wikilink(&p).unwrap_or(p))
        .collect();

    // Build adjacency map for existing canvases in the vault using strictly embedded `file` cards
    // (`o.is_embed == true`) so plain `[[Other.canvas]]` text mentions never cause false positives.
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    for (p, note) in &idx.notes {
        if note.meta.doc_kind != "canvas" || note.meta.in_trash {
            continue;
        }
        let k = nfc_lower(p);
        if k == start {
            continue;
        }
        let targets: Vec<String> = note
            .outlinks
            .iter()
            .filter(|o| o.is_embed && !o.raw.starts_with("![["))
            .filter_map(|o| {
                let target = o.resolved_path.as_deref().unwrap_or(&o.target);
                let page = target.split('#').next().unwrap_or(target).trim();
                let norm = normalize_canvas_file_path(page).unwrap_or_else(|_| page.to_string());
                is_canvas_path(&norm).then(|| nfc_lower(&norm))
            })
            .collect();
        adj.insert(k, targets);
    }

    let mut stack: Vec<(String, Vec<String>)> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    for t in direct_targets {
        let t_low = nfc_lower(&t);
        if t_low == start {
            return Some(vec![canvas_path.to_string(), t]);
        }
        if visited.insert(t_low.clone()) {
            stack.push((t_low, vec![canvas_path.to_string(), t]));
        }
    }
    while let Some((cur, chain)) = stack.pop() {
        if let Some(nexts) = adj.get(&cur) {
            for nxt in nexts {
                if *nxt == start {
                    let mut full = chain.clone();
                    full.push(canvas_path.to_string());
                    return Some(full);
                }
                if visited.insert(nxt.clone()) {
                    let mut next_chain = chain.clone();
                    next_chain.push(nxt.clone());
                    stack.push((nxt.clone(), next_chain));
                }
            }
        }
    }
    None
}

/// Index a `.canvas` file from filesystem metadata.
pub fn index_canvas_from_raw(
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
    index_canvas_from_raw_with_times(
        vault_id,
        rel_path,
        raw,
        md.len(),
        created_ms,
        mtime_ms,
        in_trash,
    )
}

/// Index a `.canvas` file into `IndexedNote` (`doc_kind = "canvas"`) extracting group/text/edge search
/// lines, `file` card & text `[[wikilink]]` outlinks, attachments, external links, tags, and checkboxes.
pub fn index_canvas_from_raw_with_times(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    size_bytes: u64,
    created_at: i64,
    updated_at: i64,
    in_trash: bool,
) -> IndexedNote {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let title = strip_canvas_ext(file_name).to_string();
    let folder = match rel_path.rsplit_once('/') {
        Some((f, _)) => f.to_string(),
        None => String::new(),
    };
    let etag = make_etag(updated_at, raw.as_bytes());

    let mut outline: Vec<OutlineHeading> = Vec::new();
    let mut outlinks: Vec<OutlinkRef> = Vec::new();
    let mut outlink_contexts: Vec<(String, String)> = Vec::new();
    let mut external_links: Vec<ExternalLinkRef> = Vec::new();
    let mut attachments: Vec<String> = Vec::new();
    let mut seen_attachments: HashSet<String> = HashSet::new();
    let mut tags: Vec<String> = Vec::new();
    let mut seen_tags: HashSet<String> = HashSet::new();
    let mut checks_done = 0usize;
    let mut checks_total = 0usize;
    let mut search_chunks: Vec<String> = Vec::new();
    let mut first_snippet: Option<String> = None;
    let mut node_count = 0usize;
    let mut edge_count = 0usize;

    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(nodes) = val.get("nodes").and_then(Value::as_array) {
            node_count = nodes.len();
            let mut virtual_line = 0usize;
            for node in nodes {
                let kind = node.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "group" => {
                        if let Some(lbl) = node.get("label").and_then(Value::as_str).map(str::trim)
                        {
                            if !lbl.is_empty() {
                                virtual_line += 1;
                                outline.push(OutlineHeading {
                                    level: 1,
                                    text: lbl.to_string(),
                                    line: virtual_line,
                                });
                                search_chunks.push(lbl.to_string());
                                if first_snippet.is_none() {
                                    first_snippet = Some(lbl.to_string());
                                }
                            }
                        }
                    }
                    "text" => {
                        if let Some(txt) = node.get("text").and_then(Value::as_str) {
                            if !txt.trim().is_empty() {
                                search_chunks.push(txt.to_string());
                                if first_snippet.is_none() {
                                    let clean = txt
                                        .lines()
                                        .map(str::trim)
                                        .find(|l| !l.is_empty())
                                        .unwrap_or("")
                                        .trim_start_matches('#')
                                        .trim()
                                        .to_string();
                                    if !clean.is_empty() {
                                        first_snippet = Some(clean);
                                    }
                                }
                            }
                            let (done, total) = count_checks(txt);
                            checks_done += done;
                            checks_total += total;
                            for tg in parse_inline_tags(txt) {
                                if seen_tags.insert(tg.to_ascii_lowercase()) {
                                    tags.push(tg);
                                }
                            }
                            for mut h in parse_outline(txt, 0) {
                                virtual_line += 1;
                                h.line = virtual_line;
                                outline.push(h);
                            }
                            for (mut link, snippet, ctx) in parse_wikilinks_with_contexts(txt, 0) {
                                virtual_line += 1;
                                link.line = virtual_line;
                                outlinks.push(link);
                                outlink_contexts.push((snippet, ctx));
                            }
                            let empty_props = Map::new();
                            external_links.extend(parse_external_links(txt, txt, &empty_props, 0));
                        }
                    }
                    "file" => {
                        if let Some(fp) = node.get("file").and_then(Value::as_str).map(str::trim) {
                            if let Ok(norm) = normalize_canvas_file_path(fp) {
                                let sub = node
                                    .get("subpath")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("");
                                let target_with_sub = if sub.is_empty() {
                                    norm.clone()
                                } else if sub.starts_with('#') {
                                    format!("{norm}{sub}")
                                } else {
                                    format!("{norm}#{sub}")
                                };
                                search_chunks.push(target_with_sub.clone());
                                virtual_line += 1;
                                if is_note_file_name(&norm) {
                                    let (heading, block_id) = if sub.is_empty() {
                                        (None, None)
                                    } else {
                                        let s = sub.trim_start_matches('#').trim();
                                        if let Some(bid) = s.strip_prefix('^') {
                                            (None, (!bid.is_empty()).then(|| bid.to_string()))
                                        } else {
                                            ((!s.is_empty()).then(|| s.to_string()), None)
                                        }
                                    };
                                    outlinks.push(OutlinkRef {
                                        raw: format!("[[{target_with_sub}]]"),
                                        target: norm.clone(),
                                        alias: None,
                                        heading,
                                        block_id,
                                        is_embed: true,
                                        in_frontmatter: false,
                                        resolved_path: None,
                                        line: virtual_line,
                                    });
                                    let snippet = format!("Canvas card: {target_with_sub}");
                                    outlink_contexts.push((snippet.clone(), snippet));
                                } else if is_supported_media_ext(&norm)
                                    || norm.contains('.')
                                {
                                    if seen_attachments.insert(norm.to_ascii_lowercase()) {
                                        attachments.push(norm);
                                    }
                                }
                            }
                        }
                    }
                    "link" => {
                        if let Some(url) = node.get("url").and_then(Value::as_str).map(str::trim) {
                            if !url.is_empty() {
                                search_chunks.push(url.to_string());
                                virtual_line += 1;
                                if url.starts_with("http://") || url.starts_with("https://") {
                                    external_links.push(ExternalLinkRef {
                                        kind: "web".into(),
                                        target: url.to_string(),
                                        label: None,
                                        line: Some(virtual_line),
                                        in_frontmatter: false,
                                    });
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(edges) = val.get("edges").and_then(Value::as_array) {
            edge_count = edges.len();
            for edge in edges {
                if let Some(lbl) = edge.get("label").and_then(Value::as_str).map(str::trim) {
                    if !lbl.is_empty() {
                        search_chunks.push(lbl.to_string());
                    }
                }
            }
        }
    }

    let plain_text = search_chunks.join("\n");
    let excerpt: String = match first_snippet {
        Some(s) => s.chars().take(180).collect(),
        None => format!("{node_count} cards · {edge_count} edges"),
    };

    let mut properties = Map::new();
    properties.insert("title".into(), json!(title));
    properties.insert("nodes".into(), json!(node_count));
    properties.insert("edges".into(), json!(edge_count));
    if !tags.is_empty() {
        properties.insert("tags".into(), json!(tags));
    }

    let meta = NoteMeta {
        vault_id: vault_id.to_string(),
        path: rel_path.to_string(),
        title: title.clone(),
        folder,
        tags,
        aliases: vec![],
        status: None,
        priority: None,
        project: None,
        due: None,
        pinned: false,
        excerpt,
        checks_done,
        checks_total,
        created_at,
        updated_at,
        size_bytes,
        etag,
        in_trash,
        sessions: vec![],
        doc_kind: "canvas".into(),
        cell_count: Some(node_count),
        kernel_lang: None,
        artifact_type: None,
    };

    IndexedNote {
        meta,
        properties,
        outline,
        blocks: vec![],
        outlinks,
        outlink_contexts,
        external_links,
        attachments,
        frontmatter_lines: 0,
        body_lower: nfc_lower(&plain_text),
        title_lower: nfc_lower(&title),
        aliases_lower: vec![],
        raw_len: size_bytes,
        mtime_ms: updated_at,
    }
}

/// Rewrite `file` node paths and `text` node Markdown/wikilinks inside a `.canvas` when a single note
/// is renamed (`from_path` -> `to_path`). Losslessly preserves all unknown fields.
pub fn rewrite_canvas_links(
    raw: &str,
    canvas_rel: &str,
    from_path: &str,
    to_path: &str,
) -> Option<String> {
    let mut doc: Value = serde_json::from_str(raw).ok()?;
    let nodes = doc.get_mut("nodes")?.as_array_mut()?;
    let from_norm = from_path.replace('\\', "/").trim_start_matches('/').to_string();
    let to_norm = to_path.replace('\\', "/").trim_start_matches('/').to_string();
    let mut changed = false;

    for node in nodes.iter_mut() {
        let Some(obj) = node.as_object_mut() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "file" => {
                if let Some(cur_file) = obj.get("file").and_then(Value::as_str) {
                    let cur_owned = cur_file.replace('\\', "/");
                    let cur_norm = cur_owned.trim_start_matches('/');
                    if cur_norm.eq_ignore_ascii_case(&from_norm) {
                        obj.insert("file".into(), Value::String(to_norm.clone()));
                        changed = true;
                    }
                }
            }
            "text" => {
                if let Some(txt) = obj.get("text").and_then(Value::as_str) {
                    if let Some(rewritten) = rewrite_all_links(txt, canvas_rel, &from_norm, &to_norm)
                    {
                        obj.insert("text".into(), Value::String(rewritten));
                        changed = true;
                    }
                }
            }
            "group" => {
                if let Some(bg) = obj.get("background").and_then(Value::as_str) {
                    let bg_owned = bg.replace('\\', "/");
                    let bg_norm = bg_owned.trim_start_matches('/');
                    if bg_norm.eq_ignore_ascii_case(&from_norm) {
                        obj.insert("background".into(), Value::String(to_norm.clone()));
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }

    if !changed {
        return None;
    }
    let mut out = serde_json::to_string_pretty(&doc).ok()?;
    out.push('\n');
    Some(out)
}

/// Rewrite `file` node paths, `group` backgrounds, and `text` node links inside a `.canvas`
/// when a folder is renamed (`from_folder` -> `to_folder`).
pub fn rewrite_canvas_links_for_move(
    raw: &str,
    canvas_rel: &str,
    from_folder: &str,
    to_folder: &str,
    moved_pairs: &[(String, String)],
) -> Option<String> {
    let mut doc: Value = serde_json::from_str(raw).ok()?;
    let nodes = doc.get_mut("nodes")?.as_array_mut()?;
    let from_prefix = format!("{}/", from_folder.trim_matches('/'));
    let to_prefix = format!("{}/", to_folder.trim_matches('/'));
    let mut changed = false;

    for node in nodes.iter_mut() {
        let Some(obj) = node.as_object_mut() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "file" => {
                if let Some(cur_file) = obj.get("file").and_then(Value::as_str) {
                    let cur_owned = cur_file.replace('\\', "/");
                    let cur_norm = cur_owned.trim_start_matches('/');
                    if let Some(rest) = cur_norm.strip_prefix(&from_prefix) {
                        obj.insert("file".into(), Value::String(format!("{to_prefix}{rest}")));
                        changed = true;
                    }
                }
            }
            "group" => {
                if let Some(bg) = obj.get("background").and_then(Value::as_str) {
                    let bg_owned = bg.replace('\\', "/");
                    let bg_norm = bg_owned.trim_start_matches('/');
                    if let Some(rest) = bg_norm.strip_prefix(&from_prefix) {
                        obj.insert(
                            "background".into(),
                            Value::String(format!("{to_prefix}{rest}")),
                        );
                        changed = true;
                    }
                }
            }
            "text" => {
                if let Some(txt) = obj.get("text").and_then(Value::as_str) {
                    let mut cur_txt = txt.to_string();
                    let mut txt_changed = false;
                    for (old_p, new_p) in moved_pairs {
                        if let Some(next) = rewrite_all_links_for_move(
                            &cur_txt,
                            canvas_rel,
                            canvas_rel,
                            old_p,
                            new_p,
                        ) {
                            cur_txt = next;
                            txt_changed = true;
                        }
                    }
                    if txt_changed {
                        obj.insert("text".into(), Value::String(cur_txt));
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }

    if !changed {
        return None;
    }
    let mut out = serde_json::to_string_pretty(&doc).ok()?;
    out.push('\n');
    Some(out)
}
