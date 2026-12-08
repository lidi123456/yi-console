//! Excalidraw `.excalidraw.png` metadata decoder and semantic board topology extractor.
//!
//! Reads the embedded `tEXt` (`application/vnd.excalidraw+json`) PNG chunk produced by Excalidraw
//! (both v2 zlib-compressed bstring payloads and legacy uncompressed JSON) in pure Rust with
//! bounded decompression, and produces a compact semantic graph summary suitable for AI MCP tools.

use anyhow::{anyhow, bail, Context, Result};
use flate2::read::ZlibDecoder;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Read;

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const EXCALIDRAW_KEYWORD: &[u8] = b"application/vnd.excalidraw+json";
/// Cap inflated Excalidraw scene JSON at 16 MiB to guard against malformed/zip-bomb PNG chunks.
const MAX_SCENE_JSON_BYTES: u64 = 16 * 1024 * 1024;

/// Check whether a relative asset path looks like an Excalidraw whiteboard image.
pub fn is_excalidraw_path(rel_path: &str) -> bool {
    let clean = rel_path.split(['?', '#']).next().unwrap_or("").trim();
    clean.to_ascii_lowercase().ends_with(".excalidraw.png")
}

/// Extract and parse the embedded Excalidraw scene JSON from a `.excalidraw.png` byte slice.
pub fn decode_excalidraw_png(png_bytes: &[u8]) -> Result<Value> {
    if png_bytes.len() < PNG_SIG.len() || &png_bytes[..8] != PNG_SIG {
        bail!("Not a valid PNG image.");
    }

    let mut pos = 8usize;
    let mut found_text: Option<String> = None;

    while pos + 12 <= png_bytes.len() {
        let len = u32::from_be_bytes([
            png_bytes[pos],
            png_bytes[pos + 1],
            png_bytes[pos + 2],
            png_bytes[pos + 3],
        ]) as usize;
        let chunk_type = &png_bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            bail!("Corrupt PNG chunk length.");
        };
        let Some(next_pos) = data_end.checked_add(4) else {
            bail!("Corrupt PNG chunk bounds.");
        };
        if next_pos > png_bytes.len() {
            bail!("Truncated PNG chunk.");
        }

        if chunk_type == b"tEXt" {
            let data = &png_bytes[data_start..data_end];
            if let Some(nul) = data.iter().position(|&b| b == 0) {
                if &data[..nul] == EXCALIDRAW_KEYWORD {
                    // PNG tEXt stores ISO-8859-1 bytes: each byte maps 1:1 to Unicode code point U+0000..U+00FF,
                    // matching how Excalidraw's `png-chunk-text` writes `JSON.stringify(encode(...))`.
                    let latin1: String = data[nul + 1..].iter().map(|&b| b as char).collect();
                    found_text = Some(latin1);
                    break;
                }
            }
        }

        if chunk_type == b"IEND" {
            break;
        }
        pos = next_pos;
    }

    let raw_meta = found_text.ok_or_else(|| {
        anyhow!("PNG file does not contain embedded Excalidraw scene metadata (application/vnd.excalidraw+json).")
    })?;

    let outer: Value = serde_json::from_str(&raw_meta)
        .context("Failed to parse Excalidraw PNG metadata JSON envelope")?;

    if outer.get("encoded").is_none() {
        if outer.get("type").and_then(Value::as_str) == Some("excalidraw") {
            return Ok(outer);
        }
        bail!("Unrecognized Excalidraw PNG metadata format.");
    }

    let encoding = outer
        .get("encoding")
        .and_then(Value::as_str)
        .unwrap_or("bstring");
    if encoding != "bstring" {
        bail!("Unsupported Excalidraw metadata encoding: {encoding}");
    }
    let encoded_str = outer
        .get("encoded")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing 'encoded' field in Excalidraw metadata."))?;
    let compressed = outer
        .get("compressed")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut raw_bytes = Vec::with_capacity(encoded_str.len());
    for ch in encoded_str.chars() {
        let code = ch as u32;
        if code > 0xFF {
            bail!("Invalid byte-string character in Excalidraw metadata.");
        }
        raw_bytes.push(code as u8);
    }

    let scene_json_str = if compressed {
        let mut decoder = ZlibDecoder::new(raw_bytes.as_slice()).take(MAX_SCENE_JSON_BYTES + 1);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .context("Failed to inflate compressed Excalidraw scene metadata")?;
        if out.len() as u64 > MAX_SCENE_JSON_BYTES {
            bail!("Decompressed Excalidraw scene exceeds 16 MiB safety limit.");
        }
        String::from_utf8(out).context("Inflated Excalidraw scene is not valid UTF-8")?
    } else {
        String::from_utf8(raw_bytes).context("Uncompressed Excalidraw scene is not valid UTF-8")?
    };

    let scene: Value = serde_json::from_str(&scene_json_str)
        .context("Failed to parse decoded Excalidraw scene JSON")?;
    Ok(scene)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn num_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite())
}

/// Convert a decoded Excalidraw scene JSON into a compact semantic topology for AI tools.
/// Drops noisy internal fields (`seed`, `versionNonce`, `updated`, etc.) while keeping exact IDs,
/// geometry, text labels, arrow bindings, and visual styles needed for `patch_board`.
pub fn summarize_board_scene(scene: &Value) -> Value {
    let elements = scene
        .get("elements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let live: Vec<&Value> = elements
        .iter()
        .filter(|el| el.get("isDeleted").and_then(Value::as_bool) != Some(true))
        .collect();

    // Map containerId -> bound text string
    let mut bound_text: HashMap<String, String> = HashMap::new();
    for el in &live {
        if el.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(cid) = el.get("containerId").and_then(Value::as_str) {
                let txt = el
                    .get("originalText")
                    .and_then(Value::as_str)
                    .or_else(|| el.get("text").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim();
                if !txt.is_empty() {
                    bound_text.insert(cid.to_string(), txt.to_string());
                }
            }
        }
    }

    let mut nodes: Vec<Value> = Vec::new();
    let mut arrows: Vec<Value> = Vec::new();
    let mut texts: Vec<Value> = Vec::new();

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for el in &live {
        let Some(kind) = el.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = el.get("id").and_then(Value::as_str) else {
            continue;
        };
        let x = num_f64(el.get("x")).unwrap_or(0.0);
        let y = num_f64(el.get("y")).unwrap_or(0.0);
        let w = num_f64(el.get("width")).unwrap_or(0.0);
        let h = num_f64(el.get("height")).unwrap_or(0.0);

        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);

        let group_ids: Vec<String> = el
            .get("groupIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        match kind {
            "rectangle" | "diamond" | "ellipse" | "frame" => {
                let mut obj = Map::new();
                obj.insert("id".into(), json!(id));
                obj.insert("type".into(), json!(kind));
                if let Some(lbl) = bound_text.get(id) {
                    obj.insert("label".into(), json!(lbl));
                } else if kind == "frame" {
                    if let Some(name) = el.get("name").and_then(Value::as_str) {
                        obj.insert("label".into(), json!(name));
                    }
                }
                obj.insert("x".into(), json!(round1(x)));
                obj.insert("y".into(), json!(round1(y)));
                obj.insert("w".into(), json!(round1(w)));
                obj.insert("h".into(), json!(round1(h)));
                if let Some(sc) = el.get("strokeColor").and_then(Value::as_str) {
                    obj.insert("strokeColor".into(), json!(sc));
                }
                if let Some(bg) = el.get("backgroundColor").and_then(Value::as_str) {
                    obj.insert("backgroundColor".into(), json!(bg));
                }
                if let Some(ss) = el.get("strokeStyle").and_then(Value::as_str) {
                    if ss != "solid" {
                        obj.insert("strokeStyle".into(), json!(ss));
                    }
                }
                if !group_ids.is_empty() {
                    obj.insert("groupIds".into(), json!(group_ids));
                }
                nodes.push(Value::Object(obj));
            }
            "arrow" | "line" => {
                let mut obj = Map::new();
                obj.insert("id".into(), json!(id));
                obj.insert("type".into(), json!(kind));
                if let Some(from) = el
                    .get("startBinding")
                    .and_then(|b| b.get("elementId"))
                    .and_then(Value::as_str)
                {
                    obj.insert("from".into(), json!(from));
                }
                if let Some(to) = el
                    .get("endBinding")
                    .and_then(|b| b.get("elementId"))
                    .and_then(Value::as_str)
                {
                    obj.insert("to".into(), json!(to));
                }
                if let Some(lbl) = bound_text.get(id) {
                    obj.insert("label".into(), json!(lbl));
                }
                obj.insert("x".into(), json!(round1(x)));
                obj.insert("y".into(), json!(round1(y)));
                let pts = el
                    .get("points")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(2);
                obj.insert("pointsCount".into(), json!(pts));
                if let Some(ss) = el.get("strokeStyle").and_then(Value::as_str) {
                    if ss != "solid" {
                        obj.insert("strokeStyle".into(), json!(ss));
                    }
                }
                if let Some(end_head) = el.get("endArrowhead").and_then(Value::as_str) {
                    obj.insert("endArrowhead".into(), json!(end_head));
                }
                if let Some(start_head) = el.get("startArrowhead").and_then(Value::as_str) {
                    obj.insert("startArrowhead".into(), json!(start_head));
                }
                if !group_ids.is_empty() {
                    obj.insert("groupIds".into(), json!(group_ids));
                }
                arrows.push(Value::Object(obj));
            }
            "text" => {
                // Skip container-bound text (already attached as `label` on its container node/arrow)
                let has_container = el
                    .get("containerId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if has_container {
                    continue;
                }
                let txt = el
                    .get("originalText")
                    .and_then(Value::as_str)
                    .or_else(|| el.get("text").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim();
                if txt.is_empty() {
                    continue;
                }
                let mut obj = Map::new();
                obj.insert("id".into(), json!(id));
                obj.insert("text".into(), json!(txt));
                obj.insert("x".into(), json!(round1(x)));
                obj.insert("y".into(), json!(round1(y)));
                obj.insert("w".into(), json!(round1(w)));
                obj.insert("h".into(), json!(round1(h)));
                if let Some(fs) = num_f64(el.get("fontSize")) {
                    obj.insert("fontSize".into(), json!(round1(fs)));
                }
                if !group_ids.is_empty() {
                    obj.insert("groupIds".into(), json!(group_ids));
                }
                texts.push(Value::Object(obj));
            }
            _ => {}
        }
    }

    let app_state = scene.get("appState");
    let dark = app_state
        .and_then(|a| a.get("exportWithDarkMode"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            app_state
                .and_then(|a| a.get("theme"))
                .and_then(Value::as_str)
                == Some("dark")
        });
    let bg = app_state
        .and_then(|a| a.get("viewBackgroundColor"))
        .and_then(Value::as_str)
        .unwrap_or(if dark { "#121212" } else { "#ffffff" });

    let bounds = if min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()
    {
        json!({
            "minX": round1(min_x),
            "minY": round1(min_y),
            "maxX": round1(max_x),
            "maxY": round1(max_y),
            "width": round1((max_x - min_x).max(0.0)),
            "height": round1((max_y - min_y).max(0.0)),
        })
    } else {
        json!(null)
    };

    json!({
        "theme": if dark { "dark" } else { "light" },
        "backgroundColor": bg,
        "elementCount": live.len(),
        "bounds": bounds,
        "nodes": nodes,
        "arrows": arrows,
        "texts": texts,
        "patchHint": "Use notes_call({ action: \"patch_board\", args: { relPath, notePath?, ops: [...] } }) referencing these element IDs to modify labels, add/connect nodes, restyle, move, or delete while preserving all untouched manual layout."
    })
}

/// Collect all user/AI-provided string fields inside a `patch_board` or `create_board` request
/// so the standard secret-detection guard inspects them before rendering or writing.
pub fn collect_board_text_for_secret_check(args: &Value) -> String {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                if !s.is_empty() {
                    out.push(s.clone());
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    walk(item, out);
                }
            }
            Value::Object(map) => {
                for (k, val) in map {
                    if matches!(
                        k.as_str(),
                        "label" | "text" | "mermaid" | "replaceMermaid" | "alt" | "summary" | "heading" | "insertAfter"
                    ) || matches!(val, Value::Array(_) | Value::Object(_))
                    {
                        walk(val, out);
                    }
                }
            }
            _ => {}
        }
    }
    walk(args, &mut out);
    out.join("\n")
}

/// Validate a `patch_board` args payload before dispatching an offscreen render to the frontend.
pub fn validate_patch_board_args(args: &Value) -> Result<()> {
    let has_replace_mermaid = args
        .get("replaceMermaid")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let ops = args.get("ops").and_then(Value::as_array);
    if !has_replace_mermaid && ops.map(|a| a.is_empty()).unwrap_or(true) {
        bail!("patch_board requires a non-empty 'ops' array or 'replaceMermaid'.");
    }
    if let Some(arr) = ops {
        if arr.len() > 200 {
            bail!("patch_board supports at most 200 ops per call.");
        }
        for (idx, op) in arr.iter().enumerate() {
            let kind = op.get("op").and_then(Value::as_str).unwrap_or("");
            match kind {
                "update_label" => {
                    if op.get("id").and_then(Value::as_str).unwrap_or("").trim().is_empty() {
                        bail!("ops[{idx}] (update_label) requires 'id'.");
                    }
                    if op.get("text").and_then(Value::as_str).is_none()
                        && op.get("label").and_then(Value::as_str).is_none()
                    {
                        bail!("ops[{idx}] (update_label) requires 'text'.");
                    }
                }
                "add_node" => {
                    if op.get("label").and_then(Value::as_str).is_none()
                        && op.get("text").and_then(Value::as_str).is_none()
                    {
                        bail!("ops[{idx}] (add_node) requires 'label'.");
                    }
                }
                "add_arrow" => {
                    if op.get("from").and_then(Value::as_str).unwrap_or("").trim().is_empty()
                        || op.get("to").and_then(Value::as_str).unwrap_or("").trim().is_empty()
                    {
                        bail!("ops[{idx}] (add_arrow) requires 'from' and 'to' node IDs.");
                    }
                }
                "update_style" | "move" | "delete" => {
                    if op.get("id").and_then(Value::as_str).unwrap_or("").trim().is_empty() {
                        bail!("ops[{idx}] ({kind}) requires 'id'.");
                    }
                }
                other => {
                    bail!(
                        "Unsupported patch_board op '{other}' at ops[{idx}]. Allowed: update_label, add_node, add_arrow, update_style, move, delete."
                    );
                }
            }
        }
    }
    Ok(())
}

/// Validate a `create_board` args payload before dispatching an offscreen render to the frontend.
pub fn validate_create_board_args(args: &Value) -> Result<()> {
    let has_mermaid = args
        .get("mermaid")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_nodes = args
        .get("nodes")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if !has_mermaid && !has_nodes {
        bail!("create_board requires either 'mermaid' source or a non-empty 'nodes' array.");
    }
    Ok(())
}

/// Test helper: wrap an Excalidraw scene JSON into a minimal valid `.excalidraw.png` using
/// Excalidraw's exact v2 compressed bstring `tEXt` format.
#[cfg(test)]
pub fn encode_test_excalidraw_png(scene: &Value, compressed: bool) -> Vec<u8> {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    let scene_str = serde_json::to_string(scene).unwrap();
    let envelope = if compressed {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(scene_str.as_bytes()).unwrap();
        let deflated = enc.finish().unwrap();
        let bstr: String = deflated.iter().map(|&b| b as char).collect();
        json!({
            "version": "1",
            "encoding": "bstring",
            "compressed": true,
            "encoded": bstr,
        })
    } else {
        scene.clone()
    };
    let meta_json = serde_json::to_string(&envelope).unwrap();
    let mut text_data = Vec::new();
    text_data.extend_from_slice(EXCALIDRAW_KEYWORD);
    text_data.push(0);
    // Write as ISO-8859-1 bytes matching Excalidraw's png-chunk-text encoder
    for ch in meta_json.chars() {
        text_data.push((ch as u32 & 0xFF) as u8);
    }

    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        // CRC32 placeholder (decoder only checks bounds; tests don't require external crc32 crate)
        out.extend_from_slice(&[0, 0, 0, 0]);
    }

    // Minimal valid 1x1 IHDR + empty IDAT + tEXt + IEND
    let mut png = Vec::new();
    png.extend_from_slice(PNG_SIG);
    push_chunk(
        &mut png,
        b"IHDR",
        &[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0],
    );
    push_chunk(&mut png, b"tEXt", &text_data);
    push_chunk(&mut png, b"IEND", &[]);
    png
}
