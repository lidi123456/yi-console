use super::parse_serialize::{
    extract_output_ref, format_human_bytes, is_history_stripped, is_output_ref,
    normalize_source_text, safe_mime_key, stream_ref_spec, to_nbformat_source_lines,
    traceback_ref_spec, validate_notebook_json, value_bytes_and_sha, DetachedOutput,
};
use super::{
    HISTORY_STRIPPED_KEY, HISTORY_STRIP_OUTPUT_BYTES, MAX_NOTEBOOK_BYTES, MAX_SINGLE_OUTPUT_BYTES,
    OUTPUT_REF_KEY,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use yi_proto::{error_codes, AppError};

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
