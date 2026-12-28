//! First-class HTML Artifact (`.html` / `.htm`) support for `yi-notes`.
//!
//! Provides path helpers, clean starter templates, metadata extraction (`<title>`,
//! `<meta name="yi-artifact-type">`, `description`, `keywords`), script/style-stripped
//! search indexing and heading outline extraction, and safe artifact `<meta>` injection.

use crate::markdown::make_etag;
use crate::types::{NoteMeta, OutlineHeading};
use crate::vault::{meta_mtime_ms, nfc_lower, strip_note_ext, IndexedNote};
use serde_json::{json, Map};
use std::collections::HashSet;
use std::time::UNIX_EPOCH;

/// Maximum HTML artifact size (2 MiB, matching `preview.inline` sandbox limit).
pub const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;

/// Return true if a filename or relative path ends with `.html` or `.htm` (ASCII case-insensitive).
pub fn is_html_path(path: &str) -> bool {
    let lower = path.trim().to_ascii_lowercase();
    lower.ends_with(".html") || lower.ends_with(".htm")
}

/// Strip a trailing `.html` or `.htm` suffix (ASCII case-insensitive).
pub fn strip_html_ext(path: &str) -> &str {
    let b = path.as_bytes();
    if b.len() >= 5 && b[b.len() - 5..].eq_ignore_ascii_case(b".html") {
        &path[..b.len() - 5]
    } else if b.len() >= 4 && b[b.len() - 4..].eq_ignore_ascii_case(b".htm") {
        &path[..b.len() - 4]
    } else {
        path
    }
}

fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

/// Generate a clean self-contained HTML5 starter template with light/dark theme support.
pub fn default_html_template(title: &str) -> String {
    let clean = title.trim();
    let display = if clean.is_empty() { "Untitled HTML" } else { clean };
    let esc = escape_html_text(display);
    format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
  <meta name=\"yi-artifact\" content=\"true\">\n\
  <meta name=\"yi-artifact-type\" content=\"html\">\n\
  <title>{esc}</title>\n\
  <style>\n\
    :root {{ color-scheme: light dark; font-family: system-ui, -apple-system, sans-serif; }}\n\
    body {{ margin: 0; padding: 32px; line-height: 1.6; }}\n\
    main {{ max-width: 820px; margin: 0 auto; }}\n\
    h1 {{ margin-top: 0; letter-spacing: -0.02em; }}\n\
  </style>\n\
</head>\n\
<body>\n\
  <main>\n\
    <h1>{esc}</h1>\n\
    <p>Start building your interactive HTML artifact here.</p>\n\
  </main>\n\
</body>\n\
</html>\n"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrefixInsertTarget {
    InsideHead(usize),
    AfterHtmlOpen(usize),
    WrapFragment,
}

fn skip_ascii_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes[pos..].starts_with(b"<!--") {
            let mut j = pos + 4;
            let mut found = None;
            while j + 2 < bytes.len() {
                if bytes[j] == b'-' && bytes[j + 1] == b'-' && bytes[j + 2] == b'>' {
                    found = Some(j + 3);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                pos = end;
                continue;
            }
            // Unclosed comment: stop here so nothing inside it is parsed as a real tag.
            return pos;
        }
        break;
    }
    pos
}

/// Strictly match an ASCII leading tag (`<!doctype`, `<html`, `<head`) at `pos`,
/// respecting quoted attribute values so `>` inside quotes never terminates early.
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

/// Inspect ONLY the strict document prologue (BOM / whitespace / comments / `<!doctype>` / `<html>` / `<head>`).
/// Never scans into `<body>` or `<script>` blocks.
fn find_safe_artifact_meta_target(raw: &str) -> PrefixInsertTarget {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        pos = 3;
    }
    pos = skip_ascii_ws_and_comments(bytes, pos);
    if let Some(after_doctype) = advance_leading_tag_ci(bytes, pos, b"<!doctype") {
        pos = skip_ascii_ws_and_comments(bytes, after_doctype);
    }
    if let Some(after_html) = advance_leading_tag_ci(bytes, pos, b"<html") {
        let head_start = skip_ascii_ws_and_comments(bytes, after_html);
        if let Some(after_head) = advance_leading_tag_ci(bytes, head_start, b"<head") {
            return PrefixInsertTarget::InsideHead(after_head);
        }
        return PrefixInsertTarget::AfterHtmlOpen(after_html);
    }
    if let Some(after_head) = advance_leading_tag_ci(bytes, pos, b"<head") {
        return PrefixInsertTarget::InsideHead(after_head);
    }
    PrefixInsertTarget::WrapFragment
}

/// Ensure an HTML document contains `<meta name="yi-artifact" content="true">` and
/// `<meta name="yi-artifact-type" content="...">` when requested, without breaking DOCTYPE or scripts.
pub fn inject_artifact_meta(raw: &str, title: &str, artifact_type: Option<&str>) -> String {
    let target = find_safe_artifact_meta_target(raw);
    let cleaned = strip_non_prose_blocks(raw);
    let lower = cleaned.to_ascii_lowercase();
    let has_art = lower.contains("name=\"yi-artifact\"") || lower.contains("name='yi-artifact'");
    let has_type =
        lower.contains("name=\"yi-artifact-type\"") || lower.contains("name='yi-artifact-type'");
    let has_title = lower.contains("<title");

    let mut snippets = String::new();
    if !has_art {
        snippets.push_str("\n  <meta name=\"yi-artifact\" content=\"true\">");
    }
    if !has_type {
        if let Some(at) = artifact_type.map(str::trim).filter(|s| !s.is_empty()) {
            snippets.push_str(&format!(
                "\n  <meta name=\"yi-artifact-type\" content=\"{}\">",
                escape_html_text(at)
            ));
        }
    }
    if !has_title && !title.trim().is_empty() {
        snippets.push_str(&format!(
            "\n  <title>{}</title>",
            escape_html_text(title.trim())
        ));
    }
    if snippets.is_empty() {
        return raw.to_string();
    }

    match target {
        PrefixInsertTarget::InsideHead(head_pos) => {
            let mut out = String::with_capacity(raw.len() + snippets.len());
            out.push_str(&raw[..head_pos]);
            out.push_str(&snippets);
            out.push_str(&raw[head_pos..]);
            out
        }
        PrefixInsertTarget::AfterHtmlOpen(html_pos) => {
            let mut out = String::with_capacity(raw.len() + snippets.len() + 20);
            out.push_str(&raw[..html_pos]);
            out.push_str("\n<head>");
            out.push_str(&snippets);
            out.push_str("\n</head>");
            out.push_str(&raw[html_pos..]);
            out
        }
        PrefixInsertTarget::WrapFragment => {
            let esc_title = escape_html_text(if title.trim().is_empty() {
                "HTML Artifact"
            } else {
                title.trim()
            });
            let at_meta = artifact_type
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|at| {
                    format!(
                        "  <meta name=\"yi-artifact-type\" content=\"{}\">\n",
                        escape_html_text(at)
                    )
                })
                .unwrap_or_default();
            format!(
                "<!doctype html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n  <meta name=\"yi-artifact\" content=\"true\">\n{at_meta}  <title>{esc_title}</title>\n</head>\n<body>\n{raw}\n</body>\n</html>\n"
            )
        }
    }
}

/// Find the byte index right after `<tag ...>` in ASCII-lowercased HTML.
fn find_tag_open_end(lower: &str, tag: &str) -> Option<usize> {
    let needle = format!("<{tag}");
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(&needle) {
        let pos = start + rel;
        let after = pos + needle.len();
        let next_b = lower.as_bytes().get(after).copied();
        if matches!(
            next_b,
            Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')
        ) {
            if let Some(gt_rel) = lower[after..].find('>') {
                return Some(after + gt_rel + 1);
            }
            return None;
        }
        start = after;
    }
    None
}

/// Locate the byte range `(open_end, close_start)` inside the first non-self-closing
/// `<tag ...>...</tag>` pair in `cleaned` (where non-prose blocks have been space-blanked
/// preserving exact 1:1 byte offsets into the original HTML).
fn find_first_tag_inner_span(cleaned: &str, tag: &str) -> Option<(usize, usize)> {
    let bytes = cleaned.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut i = 0usize;
    while i + 2 + tag_bytes.len() <= bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i + 1] != b'/' && match_tag_name_ci(bytes, i + 1, tag_bytes) {
            let name_end = i + 1 + tag_bytes.len();
            let Some((open_end, self_closing)) = scan_open_tag_end(bytes, name_end) else {
                return None;
            };
            if self_closing {
                i = open_end;
                continue;
            }
            let mut j = open_end;
            while j + 2 + tag_bytes.len() <= bytes.len() {
                if bytes[j] == b'<'
                    && bytes[j + 1] == b'/'
                    && match_tag_name_ci(bytes, j + 2, tag_bytes)
                {
                    let after_close = j + 2 + tag_bytes.len();
                    if matches!(
                        bytes.get(after_close).copied(),
                        Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')
                    ) {
                        return Some((open_end, j));
                    }
                }
                j += 1;
            }
            return None;
        }
        // Skip other HTML tags (including quoted attribute values such as `<meta content="...">`
        // or `<iframe srcdoc="...<title>...</title>...">`) so attributes cannot spoof tags.
        let next = bytes[i + 1];
        if next.is_ascii_alphabetic() || matches!(next, b'/' | b'!' | b'?') {
            if let Some((tag_end, _)) = scan_open_tag_end(bytes, i + 1) {
                i = tag_end;
                continue;
            }
        }
        i += 1;
    }
    None
}

/// Extract the text content inside the first `<tag>...</tag>` pair (ASCII case-insensitive)
/// from space-blanked prose HTML.
fn extract_first_tag_inner(cleaned: &str, tag: &str) -> Option<String> {
    let (open_end, close_start) = find_first_tag_inner_span(cleaned, tag)?;
    let inner = &cleaned[open_end..close_start];
    let stripped = strip_all_tags(inner);
    let collapsed = collapse_ws(&decode_basic_entities(&stripped));
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

/// Update (or insert) the document `<title>` element in `raw` so the indexed HTML title matches
/// `new_title` without modifying `<h1>` or any other body markup, comments, `<script>`, `<style>`,
/// or `<svg>` blocks. Returns `None` when no file edit is required.
pub fn set_html_title(raw: &str, new_title: &str, fallback_stem: &str) -> Option<String> {
    let clean = collapse_ws(new_title);
    if clean.is_empty() {
        return None;
    }
    let cleaned = strip_non_prose_blocks(raw);
    let esc = escape_html_text(&clean);

    if let Some((open_end, close_start)) = find_first_tag_inner_span(&cleaned, "title") {
        if raw.is_char_boundary(open_end) && raw.is_char_boundary(close_start) {
            let cur_inner =
                collapse_ws(&decode_basic_entities(&strip_all_tags(&raw[open_end..close_start])));
            if cur_inner == clean {
                return None;
            }
            let mut out = String::with_capacity(raw.len() + esc.len());
            out.push_str(&raw[..open_end]);
            out.push_str(&esc);
            out.push_str(&raw[close_start..]);
            return Some(out);
        }
    }

    match find_safe_artifact_meta_target(raw) {
        PrefixInsertTarget::InsideHead(head_pos) => {
            let snippet = format!("\n  <title>{esc}</title>");
            let mut out = String::with_capacity(raw.len() + snippet.len());
            out.push_str(&raw[..head_pos]);
            out.push_str(&snippet);
            out.push_str(&raw[head_pos..]);
            Some(out)
        }
        PrefixInsertTarget::AfterHtmlOpen(html_pos) => {
            let snippet = format!("\n<head>\n  <title>{esc}</title>\n</head>");
            let mut out = String::with_capacity(raw.len() + snippet.len());
            out.push_str(&raw[..html_pos]);
            out.push_str(&snippet);
            out.push_str(&raw[html_pos..]);
            Some(out)
        }
        PrefixInsertTarget::WrapFragment => {
            if extract_first_tag_inner(&cleaned, "h1").is_none() && clean == fallback_stem {
                return None;
            }
            let bytes = raw.as_bytes();
            let bom_len = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                3
            } else {
                0
            };
            let after_ws = skip_ascii_ws_and_comments(bytes, bom_len);
            if let Some(after_doctype) = advance_leading_tag_ci(bytes, after_ws, b"<!doctype") {
                let snippet = format!("\n<title>{esc}</title>");
                let mut out = String::with_capacity(raw.len() + snippet.len());
                out.push_str(&raw[..after_doctype]);
                out.push_str(&snippet);
                out.push_str(&raw[after_doctype..]);
                return Some(out);
            }
            let snippet = format!("<title>{esc}</title>\n");
            let mut out = String::with_capacity(raw.len() + snippet.len());
            out.push_str(&raw[..bom_len]);
            out.push_str(&snippet);
            out.push_str(&raw[bom_len..]);
            Some(out)
        }
    }
}

/// Extract `<meta name="..." content="...">` values by matching `name` (case-insensitive).
fn extract_meta_content(raw: &str, meta_name: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let after = start + 5;
        if !matches!(
            lower.as_bytes().get(after).copied(),
            Some(b' ' | b'\t' | b'\r' | b'\n')
        ) {
            pos = after;
            continue;
        }
        let Some(gt_rel) = lower[after..].find('>') else {
            break;
        };
        let tag_raw = &raw[start..after + gt_rel + 1];
        if let Some(name_val) = extract_attr(tag_raw, "name") {
            if name_val.eq_ignore_ascii_case(meta_name) {
                if let Some(content) = extract_attr(tag_raw, "content") {
                    let clean = decode_basic_entities(content.trim());
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                }
            }
        }
        pos = after + gt_rel + 1;
    }
    None
}

fn extract_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let raw_bytes = tag.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(rel) = lower[i..].find(attr_name) {
            let p = i + rel;
            let before_ok = p == 0
                || matches!(bytes[p - 1], b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'');
            let mut j = p + attr_name.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if before_ok && j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < raw_bytes.len() && (raw_bytes[j] == b'"' || raw_bytes[j] == b'\'') {
                    let quote = raw_bytes[j];
                    let val_start = j + 1;
                    if let Some(end_rel) = tag[val_start..].find(quote as char) {
                        return Some(tag[val_start..val_start + end_rel].to_string());
                    }
                } else if j < raw_bytes.len() {
                    let val_start = j;
                    while j < raw_bytes.len()
                        && !raw_bytes[j].is_ascii_whitespace()
                        && raw_bytes[j] != b'>'
                    {
                        j += 1;
                    }
                    return Some(tag[val_start..j].to_string());
                }
            }
            i = p + attr_name.len();
        } else {
            break;
        }
    }
    None
}

fn push_blanked_preserving_newlines(out: &mut String, slice: &str) {
    for b in slice.bytes() {
        if b == b'\n' {
            out.push('\n');
        } else {
            out.push(' ');
        }
    }
}

fn match_tag_name_ci(bytes: &[u8], pos: usize, name: &[u8]) -> bool {
    let end = pos + name.len();
    if end > bytes.len() {
        return false;
    }
    if !bytes[pos..end]
        .iter()
        .zip(name.iter())
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return false;
    }
    matches!(
        bytes.get(end).copied(),
        Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/') | None
    )
}

/// Find the byte index right after the closing `>` of an opening tag starting at `tag_start`
/// (pointing at `<`), respecting quoted attribute values. Also reports whether it is self-closing (`/>`).
fn scan_open_tag_end(bytes: &[u8], name_end: usize) -> Option<(usize, bool)> {
    let mut i = name_end;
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
                    let mut k = i;
                    while k > name_end && bytes[k - 1].is_ascii_whitespace() {
                        k -= 1;
                    }
                    let self_closing = k > name_end && bytes[k - 1] == b'/';
                    return Some((i + 1, self_closing));
                }
            }
        }
        i += 1;
    }
    None
}

/// Single-pass O(L) stripper for `<script>`, `<style>`, `<svg>`, `<noscript>`, `<template>`,
/// and `<!-- ... -->`. Handles self-closing tags (e.g. `<svg class="icon" />`) without
/// truncating the rest of the document, and preserves all `\n` characters so outline line
/// numbers remain exact.
fn strip_non_prose_blocks(raw: &str) -> String {
    const NON_PROSE_TAGS: [&[u8]; 5] = [b"script", b"style", b"svg", b"noscript", b"template"];
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut copy_from = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        // HTML comments: <!-- ... -->
        if bytes[i..].starts_with(b"<!--") {
            out.push_str(&raw[copy_from..i]);
            let mut j = i + 4;
            let mut end = bytes.len();
            while j + 2 < bytes.len() {
                if bytes[j] == b'-' && bytes[j + 1] == b'-' && bytes[j + 2] == b'>' {
                    end = j + 3;
                    break;
                }
                j += 1;
            }
            push_blanked_preserving_newlines(&mut out, &raw[i..end]);
            i = end;
            copy_from = end;
            continue;
        }

        // Check for opening non-prose tags
        let matched_tag = NON_PROSE_TAGS
            .iter()
            .copied()
            .find(|tag| match_tag_name_ci(bytes, i + 1, tag));
        let Some(tag) = matched_tag else {
            i += 1;
            continue;
        };

        let name_end = i + 1 + tag.len();
        out.push_str(&raw[copy_from..i]);
        let Some((open_end, self_closing)) = scan_open_tag_end(bytes, name_end) else {
            // Unclosed opening tag: strip to EOF preserving newlines.
            push_blanked_preserving_newlines(&mut out, &raw[i..]);
            copy_from = bytes.len();
            break;
        };
        if self_closing {
            // Self-closing tag (e.g., `<svg class="icon" />`): strip only this tag.
            push_blanked_preserving_newlines(&mut out, &raw[i..open_end]);
            i = open_end;
            copy_from = open_end;
            continue;
        }

        let is_raw_text = tag == b"script" || tag == b"style";
        let mut j = open_end;
        let mut depth: usize = 1;
        let mut block_end = bytes.len();
        while j < bytes.len() {
            if bytes[j] != b'<' {
                j += 1;
                continue;
            }
            if j + 2 <= bytes.len() && bytes[j + 1] == b'/' && match_tag_name_ci(bytes, j + 2, tag)
            {
                let close_name_end = j + 2 + tag.len();
                let mut k = close_name_end;
                while k < bytes.len() && bytes[k] != b'>' {
                    k += 1;
                }
                let close_end = if k < bytes.len() { k + 1 } else { bytes.len() };
                depth -= 1;
                j = close_end;
                if depth == 0 {
                    block_end = close_end;
                    break;
                }
                continue;
            }
            if !is_raw_text && match_tag_name_ci(bytes, j + 1, tag) {
                let nested_name_end = j + 1 + tag.len();
                if let Some((nested_end, nested_sc)) = scan_open_tag_end(bytes, nested_name_end) {
                    if !nested_sc {
                        depth += 1;
                    }
                    j = nested_end;
                    continue;
                }
            }
            j += 1;
        }
        push_blanked_preserving_newlines(&mut out, &raw[i..block_end]);
        i = block_end;
        copy_from = block_end;
    }

    if copy_from < raw.len() {
        out.push_str(&raw[copy_from..]);
    }
    out
}

fn strip_all_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(4096));
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

/// Extract `<h1>`..`<h6>` headings with approximate 1-based line numbers.
fn extract_html_outline(raw: &str) -> Vec<OutlineHeading> {
    let mut out = Vec::new();
    let lower = raw.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0usize;
    while pos + 3 < bytes.len() {
        let Some(rel) = lower[pos..].find("<h") else {
            break;
        };
        let start = pos + rel;
        let lvl_byte = bytes.get(start + 2).copied().unwrap_or(0);
        if (b'1'..=b'6').contains(&lvl_byte) {
            let after = start + 3;
            if matches!(
                bytes.get(after).copied(),
                Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')
            ) {
                if let Some(gt_rel) = lower[after..].find('>') {
                    let inner_start = after + gt_rel + 1;
                    let close_tag = format!("</h{}>", (lvl_byte as char));
                    if let Some(end_rel) = lower[inner_start..].find(&close_tag) {
                        let inner = &raw[inner_start..inner_start + end_rel];
                        let text = collapse_ws(&decode_basic_entities(&strip_all_tags(inner)));
                        if !text.is_empty() {
                            let line = raw[..start].bytes().filter(|&b| b == b'\n').count() + 1;
                            out.push(OutlineHeading {
                                level: lvl_byte - b'0',
                                text,
                                line,
                            });
                        }
                        pos = inner_start + end_rel + close_tag.len();
                        continue;
                    }
                }
            }
        }
        pos = start + 2;
    }
    out
}

pub fn index_html_from_raw(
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
    index_html_from_raw_with_times(
        vault_id,
        rel_path,
        raw,
        md.len(),
        created_ms,
        mtime_ms,
        in_trash,
    )
}

/// Extract visible prose lines from an HTML document, preserving 1-based physical line numbers
/// while blanking `<script>`/`<style>`/`<svg>`/`<!-- comment -->` blocks and stripping HTML tags
/// + decoding basic entities so Stage 1 (`body_lower` / FTS5) and Stage 2 line search stay aligned.
pub fn extract_html_prose_lines(raw: &str) -> Vec<(usize, String)> {
    let cleaned = strip_non_prose_blocks(raw);
    let low = cleaned.to_ascii_lowercase();
    let (body_start_line, body_slice) = if let Some(b_start) = find_tag_open_end(&low, "body") {
        let b_end = low[b_start..]
            .find("</body")
            .map(|r| b_start + r)
            .unwrap_or(cleaned.len());
        let prefix_newlines = cleaned[..b_start].bytes().filter(|&b| b == b'\n').count();
        (prefix_newlines + 1, &cleaned[b_start..b_end])
    } else {
        (1, cleaned.as_str())
    };
    let mut out = Vec::new();
    for (idx, line) in body_slice.lines().enumerate() {
        let prose = collapse_ws(&decode_basic_entities(&strip_all_tags(line)));
        if !prose.is_empty() {
            out.push((body_start_line + idx, prose));
        }
    }
    out
}

pub fn index_html_from_raw_with_times(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    size_bytes: u64,
    created_at: i64,
    updated_at: i64,
    in_trash: bool,
) -> IndexedNote {
    let etag = make_etag(updated_at, raw.as_bytes());
    let logical_rel = if in_trash {
        rel_path.strip_prefix(".trash/").unwrap_or(rel_path)
    } else {
        rel_path
    };
    let (folder, file_name) = match logical_rel.rsplit_once('/') {
        Some((f, n)) => (f.to_string(), n),
        None => (String::new(), logical_rel),
    };
    let stem = strip_note_ext(file_name).to_string();

    let cleaned_html = strip_non_prose_blocks(raw);
    let title = extract_first_tag_inner(&cleaned_html, "title")
        .or_else(|| extract_first_tag_inner(&cleaned_html, "h1"))
        .unwrap_or_else(|| stem.clone());

    let artifact_type = extract_meta_content(raw, "yi-artifact-type");
    let meta_desc = extract_meta_content(raw, "description");
    let mut tags: Vec<String> = Vec::new();
    let mut seen_tags: HashSet<String> = HashSet::new();
    if let Some(kw) = extract_meta_content(raw, "keywords") {
        for part in kw.split(',') {
            let t = part.trim().trim_start_matches('#');
            if !t.is_empty() && seen_tags.insert(t.to_ascii_lowercase()) {
                tags.push(t.to_string());
            }
        }
    }

    let outline = extract_html_outline(&cleaned_html);
    let body_slice = {
        let low = cleaned_html.to_ascii_lowercase();
        if let Some(b_start) = find_tag_open_end(&low, "body") {
            let b_end = low[b_start..]
                .find("</body")
                .map(|r| b_start + r)
                .unwrap_or(cleaned_html.len());
            &cleaned_html[b_start..b_end]
        } else {
            cleaned_html.as_str()
        }
    };
    let plain_text = collapse_ws(&decode_basic_entities(&strip_all_tags(body_slice)));
    let excerpt_src = meta_desc.as_deref().unwrap_or(plain_text.as_str());
    let excerpt: String = excerpt_src.chars().take(220).collect();

    let mut properties = Map::new();
    properties.insert("title".into(), json!(title));
    if let Some(ref at) = artifact_type {
        properties.insert("artifact_type".into(), json!(at));
    }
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
        checks_done: 0,
        checks_total: 0,
        created_at,
        updated_at,
        size_bytes,
        etag,
        in_trash,
        sessions: vec![],
        doc_kind: "html".into(),
        cell_count: None,
        kernel_lang: None,
        artifact_type,
    };

    IndexedNote {
        meta,
        properties,
        outline,
        blocks: vec![],
        outlinks: vec![],
        outlink_contexts: vec![],
        external_links: vec![],
        attachments: vec![],
        frontmatter_lines: 0,
        body_lower: nfc_lower(&plain_text),
        title_lower: nfc_lower(&title),
        aliases_lower: vec![],
        raw_len: size_bytes,
        mtime_ms: updated_at,
    }
}
