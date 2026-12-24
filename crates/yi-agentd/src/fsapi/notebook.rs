use super::{is_directory_err, map_not_found, mtime};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use yi_proto::{error_codes, AppError};

/// Dedicated `.ipynb` notebook limits (keeps generic `MAX_READ` at 1 MiB unchanged)
pub(super) const MAX_NOTEBOOK_READ: u64 = 20 * 1024 * 1024;
const DEFAULT_INLINE_OUTPUT_BYTES: usize = 128 * 1024;
pub(super) const MAX_SINGLE_OUTPUT_BYTES: usize = 10 * 1024 * 1024;

fn ensure_ipynb_path(p: &Path) -> Result<()> {
    let ok = p
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ipynb"));
    if !ok {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebookPath",
            "Path must have a .ipynb extension",
        )
        .into());
    }
    Ok(())
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn notebook_etag(mod_ms: i64, bytes: &[u8]) -> String {
    let full = sha256_hex_bytes(bytes);
    format!("{mod_ms}:{}", &full[..16])
}

fn sanitize_output_ref_key(key: &str) -> String {
    key.replace(['/', '+'], "_")
}

fn notebook_conflict(msg: &'static str) -> anyhow::Error {
    AppError::coded(error_codes::CONFLICT, "fs.modifiedConflict", msg).into()
}

fn notebook_invalid_ref_err() -> anyhow::Error {
    AppError::coded(
        error_codes::CONFLICT,
        "fs.invalidNotebook",
        "Unresolved or invalid notebook output reference; reload before saving",
    )
    .into()
}

fn notebook_too_large_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.notebookTooLarge",
        "Notebook exceeds the 20MB size limit",
    )
    .param("limitMb", 20)
    .into()
}

fn notebook_output_too_large_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.notebookOutputTooLarge",
        "Notebook output exceeds the 10MB size limit",
    )
    .param("limitMb", 10)
    .into()
}

fn notebook_non_regular_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.invalidPath",
        "Notebook path must be a regular file",
    )
    .into()
}

/// Resolve an existing notebook path: dereference symlinks (rejecting dangling symlinks and
/// non-`.ipynb` targets) and reject directories or non-regular files (such as FIFOs or devices)
/// before opening so `spawn_blocking` cannot hang.
fn resolve_existing_notebook_path(p: &Path) -> Result<std::path::PathBuf> {
    let sym_meta = std::fs::symlink_metadata(p).map_err(|e| map_not_found(p, e))?;
    if sym_meta.file_type().is_symlink() {
        let resolved = std::fs::canonicalize(p).map_err(|e| map_not_found(p, e))?;
        ensure_ipynb_path(&resolved)?;
        let target_meta = std::fs::symlink_metadata(&resolved).map_err(|e| map_not_found(&resolved, e))?;
        if target_meta.is_dir() {
            return Err(is_directory_err());
        }
        if !target_meta.is_file() {
            return Err(notebook_non_regular_err());
        }
        return Ok(resolved);
    }
    if sym_meta.is_dir() {
        return Err(is_directory_err());
    }
    if !sym_meta.is_file() {
        return Err(notebook_non_regular_err());
    }
    Ok(p.to_path_buf())
}

fn read_notebook_bytes(p: &Path) -> Result<(Vec<u8>, std::fs::Metadata, std::path::PathBuf)> {
    let target = resolve_existing_notebook_path(p)?;
    let f = match std::fs::File::open(&target) {
        Ok(f) => f,
        Err(e) => {
            if std::fs::metadata(&target).is_ok_and(|m| m.is_dir()) {
                return Err(is_directory_err());
            }
            return Err(map_not_found(&target, e));
        }
    };
    let meta = f.metadata()?;
    if meta.is_dir() {
        return Err(is_directory_err());
    }
    if !meta.is_file() {
        return Err(notebook_non_regular_err());
    }
    if meta.len() > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(MAX_NOTEBOOK_READ + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }
    Ok((buf, meta, target))
}

fn parse_notebook_json(bytes: &[u8]) -> Result<Value> {
    let doc: Value = serde_json::from_slice(bytes).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebook",
            format!("Invalid .ipynb JSON: {e}"),
        )
    })?;
    if !doc.is_object() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebook",
            "Invalid .ipynb JSON: expected top-level object",
        )
        .into());
    }
    Ok(doc)
}

fn is_yi_output_ref(v: &Value) -> Option<&Value> {
    let obj = v.as_object()?;
    (obj.len() == 1).then(|| obj.get("__yiOutputRef")).flatten()
}

fn value_contains_yi_output_ref(v: &Value) -> bool {
    match v {
        Value::Object(map) => {
            if map.contains_key("__yiOutputRef") {
                return true;
            }
            map.values().any(value_contains_yi_output_ref)
        }
        Value::Array(arr) => arr.iter().any(value_contains_yi_output_ref),
        _ => false,
    }
}

/// Check strictly within `cells[*].outputs[*]` whether any `__yiOutputRef` placeholder is present.
fn has_yi_output_ref_in_outputs(doc: &Value) -> bool {
    let Some(cells) = doc.get("cells").and_then(Value::as_array) else {
        return false;
    };
    for cell in cells {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        if outputs.iter().any(value_contains_yi_output_ref) {
            return true;
        }
    }
    false
}

fn visit_notebook_outputs<F>(doc: &Value, mut f: F)
where
    F: FnMut(String, String, &Value),
{
    let Some(cells) = doc.get("cells").and_then(Value::as_array) else {
        return;
    };
    for (ci, cell) in cells.iter().enumerate() {
        let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
            continue;
        };
        for (oi, output) in outputs.iter().enumerate() {
            if let Some(data) = output.get("data").and_then(Value::as_object) {
                for (mime, val) in data {
                    let safe = sanitize_output_ref_key(mime);
                    let ref_id = format!("c{ci}-o{oi}-{safe}");
                    f(ref_id, mime.clone(), val);
                }
            }
            let out_type = output.get("output_type").and_then(Value::as_str).unwrap_or("");
            if out_type == "stream" {
                if let Some(val) = output.get("text").filter(|v| !v.is_null()) {
                    let stream_name = output
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("stdout");
                    let kind = format!("stream/{stream_name}");
                    let safe = sanitize_output_ref_key(&kind);
                    let ref_id = format!("c{ci}-o{oi}-{safe}");
                    f(ref_id, kind, val);
                }
            } else if out_type == "error" {
                if let Some(val) = output.get("traceback").filter(|v| !v.is_null()) {
                    let kind = "error/traceback".to_string();
                    let safe = sanitize_output_ref_key(&kind);
                    let ref_id = format!("c{ci}-o{oi}-{safe}");
                    f(ref_id, kind, val);
                }
            }
        }
    }
}

pub(super) fn detach_notebook_outputs(doc: &mut Value, threshold: usize) -> Result<usize> {
    let mut detached = 0usize;
    let Some(cells) = doc.get_mut("cells").and_then(Value::as_array_mut) else {
        return Ok(0);
    };
    for (ci, cell) in cells.iter_mut().enumerate() {
        let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
            continue;
        };
        for (oi, output) in outputs.iter_mut().enumerate() {
            let Some(out_obj) = output.as_object_mut() else {
                continue;
            };
            if let Some(data) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                for (mime, val) in data.iter_mut() {
                    if is_yi_output_ref(val).is_some() {
                        continue;
                    }
                    let serialized = serde_json::to_vec(val)?;
                    if serialized.len() > threshold {
                        let safe = sanitize_output_ref_key(mime);
                        let ref_id = format!("c{ci}-o{oi}-{safe}");
                        let sha = sha256_hex_bytes(&serialized);
                        *val = json!({
                            "__yiOutputRef": {
                                "id": ref_id,
                                "mime": mime,
                                "bytes": serialized.len(),
                                "sha256": sha,
                            }
                        });
                        detached += 1;
                    }
                }
            }
            let out_type = out_obj
                .get("output_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if out_type == "stream" {
                let stream_name = out_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("stdout")
                    .to_string();
                if let Some(val) = out_obj
                    .get_mut("text")
                    .filter(|v| !v.is_null() && is_yi_output_ref(v).is_none())
                {
                    let serialized = serde_json::to_vec(val)?;
                    if serialized.len() > threshold {
                        let kind = format!("stream/{stream_name}");
                        let safe = sanitize_output_ref_key(&kind);
                        let ref_id = format!("c{ci}-o{oi}-{safe}");
                        let sha = sha256_hex_bytes(&serialized);
                        *val = json!({
                            "__yiOutputRef": {
                                "id": ref_id,
                                "mime": kind,
                                "bytes": serialized.len(),
                                "sha256": sha,
                            }
                        });
                        detached += 1;
                    }
                }
            } else if out_type == "error" {
                if let Some(val) = out_obj
                    .get_mut("traceback")
                    .filter(|v| !v.is_null() && is_yi_output_ref(v).is_none())
                {
                    let serialized = serde_json::to_vec(val)?;
                    if serialized.len() > threshold {
                        let kind = "error/traceback";
                        let safe = sanitize_output_ref_key(kind);
                        let ref_id = format!("c{ci}-o{oi}-{safe}");
                        let sha = sha256_hex_bytes(&serialized);
                        *val = json!({
                            "__yiOutputRef": {
                                "id": ref_id,
                                "mime": kind,
                                "bytes": serialized.len(),
                                "sha256": sha,
                            }
                        });
                        detached += 1;
                    }
                }
            }
        }
    }
    Ok(detached)
}

fn rehydrate_output_slot(
    val: &mut Value,
    by_id_sha: &HashMap<(String, String), (Value, usize)>,
    by_sha: &HashMap<String, (Value, usize)>,
    running_bytes: &mut usize,
) -> Result<()> {
    let (id, sha) = {
        let Some(ref_meta) = is_yi_output_ref(val) else {
            return Ok(());
        };
        let id = ref_meta
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let sha = ref_meta
            .get("sha256")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        (id, sha)
    };
    if id.is_empty() || sha.is_empty() {
        return Err(notebook_invalid_ref_err());
    }
    let found = by_id_sha
        .get(&(id, sha.clone()))
        .or_else(|| by_sha.get(&sha));
    match found {
        Some((raw, orig_bytes)) => {
            let placeholder_bytes = serde_json::to_vec(val).map(|v| v.len()).unwrap_or(0);
            let next_bytes = running_bytes
                .saturating_sub(placeholder_bytes)
                .saturating_add(*orig_bytes);
            if next_bytes as u64 > MAX_NOTEBOOK_READ {
                return Err(notebook_too_large_err());
            }
            *running_bytes = next_bytes;
            *val = raw.clone();
            Ok(())
        }
        None => Err(notebook_invalid_ref_err()),
    }
}

fn rehydrate_notebook_outputs(
    doc: &mut Value,
    by_id_sha: &HashMap<(String, String), (Value, usize)>,
    by_sha: &HashMap<String, (Value, usize)>,
    initial_bytes: usize,
) -> Result<()> {
    let mut running_bytes = initial_bytes;
    if let Some(cells) = doc.get_mut("cells").and_then(Value::as_array_mut) {
        for cell in cells.iter_mut() {
            let Some(outputs) = cell.get_mut("outputs").and_then(Value::as_array_mut) else {
                continue;
            };
            for output in outputs.iter_mut() {
                let Some(out_obj) = output.as_object_mut() else {
                    continue;
                };
                if let Some(data) = out_obj.get_mut("data").and_then(Value::as_object_mut) {
                    for val in data.values_mut() {
                        rehydrate_output_slot(val, by_id_sha, by_sha, &mut running_bytes)?;
                    }
                }
                if let Some(val) = out_obj.get_mut("text") {
                    rehydrate_output_slot(val, by_id_sha, by_sha, &mut running_bytes)?;
                }
                if let Some(val) = out_obj.get_mut("traceback") {
                    rehydrate_output_slot(val, by_id_sha, by_sha, &mut running_bytes)?;
                }
            }
        }
    }
    if has_yi_output_ref_in_outputs(doc) {
        return Err(notebook_invalid_ref_err());
    }
    Ok(())
}

fn atomic_write_notebook(
    p: &Path,
    bytes: &[u8],
    preserve_perms: Option<&std::fs::Permissions>,
) -> Result<()> {
    #[cfg(not(unix))]
    let _ = preserve_perms;
    let parent = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    // Use a fixed-length temp filename to avoid ENAMETOOLONG on long notebook names.
    let tmp = parent.join(format!(".yi-nb-tmp.{}", uuid::Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if preserve_perms.is_some() {
            use std::os::unix::fs::OpenOptionsExt;
            // Create restricted before writing sensitive content, then restore original perms.
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        let _ = f.sync_all();
        #[cfg(unix)]
        if let Some(perms) = preserve_perms {
            f.set_permissions(perms.clone())?;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Read a `.ipynb` notebook (up to 20 MiB), detaching any cell output payload larger than
/// `max_inline_output_bytes` (default 128 KiB) into a `__yiOutputRef` placeholder.
/// Passing `Some(0)` disables detachment and returns the full raw JSON untouched.
pub fn read_notebook(path: &str, max_inline_output_bytes: Option<usize>) -> Result<Value> {
    let p = crate::paths::expand(path);
    ensure_ipynb_path(&p)?;
    let (bytes, meta, _) = read_notebook_bytes(&p)?;
    let mod_ms = mtime(&meta);
    let etag = notebook_etag(mod_ms, &bytes);
    let mut doc = parse_notebook_json(&bytes)?;
    let threshold = max_inline_output_bytes.unwrap_or(DEFAULT_INLINE_OUTPUT_BYTES);
    let detached_count = if threshold == 0 {
        0
    } else {
        detach_notebook_outputs(&mut doc, threshold)?
    };
    let content = if detached_count == 0 {
        String::from_utf8(bytes).map_err(|e| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidNotebook",
                format!("Invalid .ipynb UTF-8: {e}"),
            )
        })?
    } else {
        serde_json::to_string(&doc)?
    };
    Ok(json!({
        "path": p.display().to_string(),
        "size": meta.len(),
        "modified": mod_ms,
        "etag": etag,
        "content": content,
        "detachedCount": detached_count,
        "truncated": false,
    }))
}

/// Lazily fetch a single detached `.ipynb` output value by `ref_id`, enforcing optional `expected_etag`
/// and `expected_sha256` consistency checks and the 10 MiB single-output limit.
pub fn read_notebook_output(
    path: &str,
    ref_id: &str,
    expected_etag: Option<&str>,
    expected_sha256: Option<&str>,
) -> Result<Value> {
    let p = crate::paths::expand(path);
    ensure_ipynb_path(&p)?;
    let ref_id = ref_id.trim();
    let (bytes, meta, _) = read_notebook_bytes(&p)?;
    let disk_etag = notebook_etag(mtime(&meta), &bytes);
    let expected_etag = expected_etag.map(str::trim).filter(|e| !e.is_empty());
    let expected_sha = expected_sha256.map(str::trim).filter(|s| !s.is_empty());
    if expected_etag.is_some_and(|e| e != disk_etag) {
        return Err(notebook_conflict("Notebook changed on disk"));
    }
    let doc = parse_notebook_json(&bytes)?;
    let mut exact_match: Option<(String, Value, String, usize)> = None;
    let mut sha_fallback: Option<(String, Value, String, usize)> = None;
    let mut id_only_match: Option<(String, Value)> = None;
    visit_notebook_outputs(&doc, |id, mime, val| {
        if exact_match.is_some() || (expected_sha.is_none() && id_only_match.is_some()) {
            return;
        }
        if let Some(exp_sha) = expected_sha {
            if let Ok(serialized) = serde_json::to_vec(val) {
                let sha = sha256_hex_bytes(&serialized);
                if sha.eq_ignore_ascii_case(exp_sha) {
                    if id == ref_id {
                        exact_match = Some((mime, val.clone(), sha, serialized.len()));
                    } else if sha_fallback.is_none() {
                        sha_fallback = Some((mime, val.clone(), sha, serialized.len()));
                    }
                }
            }
        } else if id == ref_id {
            id_only_match = Some((mime, val.clone()));
        }
    });
    let (mime, value, sha, raw_len) = if expected_sha.is_some() {
        let Some(found) = exact_match.or(sha_fallback) else {
            return Err(notebook_conflict("Notebook output changed on disk"));
        };
        found
    } else {
        let Some((mime, value)) = id_only_match else {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "fs.notebookOutputNotFound",
                format!("Notebook output reference not found: {ref_id}"),
            )
            .param("refId", ref_id)
            .into());
        };
        let serialized = serde_json::to_vec(&value)?;
        let raw_len = serialized.len();
        let sha = sha256_hex_bytes(&serialized);
        (mime, value, sha, raw_len)
    };
    if raw_len > MAX_SINGLE_OUTPUT_BYTES {
        return Err(notebook_output_too_large_err());
    }
    Ok(json!({
        "refId": ref_id,
        "mime": mime,
        "value": value,
        "sha256": sha,
        "bytes": raw_len,
        "etag": disk_etag,
    }))
}

/// Atomically save a `.ipynb` notebook after checking `expected_etag` and losslessly rehydrating
/// any `__yiOutputRef` placeholders from the original on-disk notebook outputs.
pub fn write_notebook(path: &str, content: &str, expected_etag: Option<&str>) -> Result<Value> {
    let p = crate::paths::expand(path);
    ensure_ipynb_path(&p)?;
    if content.len() as u64 > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }
    let mut doc = parse_notebook_json(content.as_bytes())?;
    if !doc.get("cells").is_some_and(Value::is_array) {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.invalidNotebook",
            "Invalid .ipynb JSON: expected object with cells array",
        )
        .into());
    }

    let expected_etag = expected_etag.map(str::trim).filter(|e| !e.is_empty());
    let mut by_id_sha: HashMap<(String, String), (Value, usize)> = HashMap::new();
    let mut by_sha: HashMap<String, (Value, usize)> = HashMap::new();
    let (write_target, existing_perms) = match std::fs::symlink_metadata(&p) {
        Ok(_) => {
            let (disk_bytes, disk_meta, resolved_target) = read_notebook_bytes(&p)?;
            let disk_etag = notebook_etag(mtime(&disk_meta), &disk_bytes);
            if expected_etag.is_some_and(|e| e != disk_etag) {
                return Err(notebook_conflict("Notebook changed on disk"));
            }
            if let Ok(disk_doc) = parse_notebook_json(&disk_bytes) {
                visit_notebook_outputs(&disk_doc, |ref_id, _mime, val| {
                    if is_yi_output_ref(val).is_some() {
                        return;
                    }
                    if let Ok(serialized) = serde_json::to_vec(val) {
                        let byte_len = serialized.len();
                        let sha = sha256_hex_bytes(&serialized);
                        by_id_sha.insert((ref_id, sha.clone()), (val.clone(), byte_len));
                        by_sha.entry(sha).or_insert_with(|| (val.clone(), byte_len));
                    }
                });
            }
            (resolved_target, Some(disk_meta.permissions()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if expected_etag.is_some() {
                return Err(notebook_conflict("Notebook changed on disk"));
            }
            (p.clone(), None)
        }
        Err(e) => return Err(e.into()),
    };

    let rehydrated_text: Option<String> = if has_yi_output_ref_in_outputs(&doc) {
        rehydrate_notebook_outputs(&mut doc, &by_id_sha, &by_sha, content.len())?;
        let mut formatted = serde_json::to_string_pretty(&doc)?;
        formatted.push('\n');
        if formatted.len() as u64 > MAX_NOTEBOOK_READ {
            // Fall back to compact JSON so legitimate dense notebooks (e.g. GeoJSON/Plotly arrays)
            // don't exceed the 20 MiB limit solely due to pretty-printing whitespace.
            let mut compact = serde_json::to_string(&doc)?;
            compact.push('\n');
            formatted = compact;
        }
        Some(formatted)
    } else {
        None
    };
    let out_bytes = rehydrated_text
        .as_deref()
        .map(str::as_bytes)
        .unwrap_or_else(|| content.as_bytes());
    if out_bytes.len() as u64 > MAX_NOTEBOOK_READ {
        return Err(notebook_too_large_err());
    }

    atomic_write_notebook(&write_target, out_bytes, existing_perms.as_ref())?;
    let new_meta = std::fs::metadata(&write_target)?;
    let new_mod = mtime(&new_meta);
    let new_etag = notebook_etag(new_mod, out_bytes);
    Ok(json!({
        "path": p.display().to_string(),
        "size": new_meta.len(),
        "modified": new_mod,
        "etag": new_etag,
    }))
}
