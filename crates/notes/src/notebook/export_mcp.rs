use super::parse_serialize::{
    collect_read_cells, extract_cell_plain_outputs, extract_kernel_lang, is_history_stripped,
    is_output_ref, normalize_source_text, read_cell_type_and_source, strip_notebook_ext,
    truncate_utf8, value_bytes_and_sha,
};
use crate::markdown::{apply_properties, parse_outline, prop_string, validate_property_keys};
use crate::types::VaultConfig;
use crate::vault::{detect_image_mime, save_image_asset};
use anyhow::{bail, Result};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use yi_proto::{error_codes, AppError};

const MAX_MCP_TEXT_OUTPUT_BYTES: usize = 4 * 1024;
const MAX_MCP_RICH_INLINE_BYTES: usize = 2 * 1024;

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
