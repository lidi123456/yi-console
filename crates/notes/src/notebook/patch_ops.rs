use super::parse_serialize::{
    extract_output_ref, generate_cell_id, is_valid_cell_id, normalize_source_text,
    to_nbformat_source_lines, validate_notebook_json, value_bytes_and_sha,
};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use yi_proto::{error_codes, AppError};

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

/// Sync `metadata.yi_console.title` on an nbformat v4 notebook during rename whenever an embedded
/// title (`metadata.yi_console.title` or first Markdown H1) or explicit display title would
/// otherwise disagree with the renamed title. Returns `Ok(None)` for unchanged, non-v4, or
/// invalid JSON notebooks so renames never fail on legacy files.
pub fn sync_notebook_title(
    raw: &str,
    new_title: &str,
    fallback_stem: &str,
) -> Result<Option<String>> {
    let clean = new_title.trim();
    if clean.is_empty() {
        return Ok(None);
    }
    let Ok(root) = validate_notebook_json(raw) else {
        return Ok(None);
    };
    let existing_prop_title = root
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("yi_console"))
        .and_then(Value::as_object)
        .and_then(|yi| crate::markdown::prop_string(yi, "title"));
    if existing_prop_title.as_deref() == Some(clean) {
        return Ok(None);
    }
    let mut first_h1: Option<String> = None;
    for (cell, is_v3) in super::parse_serialize::collect_read_cells(&root) {
        let (cell_type, source) = super::parse_serialize::read_cell_type_and_source(cell, is_v3);
        if cell_type == "markdown" {
            if let Some(h) = crate::markdown::parse_outline(&source, 0)
                .into_iter()
                .find(|h| h.level == 1)
            {
                first_h1 = Some(h.text);
                break;
            }
        }
    }
    let needs_patch = existing_prop_title.is_some()
        || first_h1.as_deref().is_some_and(|h| h != clean)
        || clean != fallback_stem;
    if !needs_patch {
        return Ok(None);
    }
    let mut patch = Map::new();
    patch.insert("title".into(), json!(clean));
    let updated = apply_notebook_properties(raw, &patch, false)?;
    Ok(Some(updated))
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
