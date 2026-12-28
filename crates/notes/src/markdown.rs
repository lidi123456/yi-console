//! Lossless YAML frontmatter parsing/patching and Markdown analysis (outline, checkboxes, wikilinks, tags, secrets).

use crate::types::{AnchorCandidate, ExternalLinkRef, NoteBlock, OutlinkRef, OutlineHeading};
use regex::Regex;
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

/// Valid normalized status values for opt-in task tracking on notes.
pub const VALID_STATUSES: &[&str] = &["todo", "in_progress", "in_review", "done", "archived"];
pub const VALID_PRIORITIES: &[&str] = &["low", "medium", "high"];

#[derive(Debug, Clone)]
pub struct ParsedDoc {
    pub properties: Map<String, Value>,
    pub body: String,
    /// Number of lines occupied by frontmatter (0 if absent), so body line `i` is file line `frontmatter_lines + i`.
    pub frontmatter_lines: usize,
    pub eol: &'static str,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn make_etag(mtime_ms: i64, content: &[u8]) -> String {
    let hash = sha256_hex(content);
    format!("{mtime_ms}:{}", &hash[..16])
}

/// Detect dominant line ending.
fn detect_eol(raw: &str) -> &'static str {
    if raw.contains("\r\n") { "\r\n" } else { "\n" }
}

fn looks_like_yaml_frontmatter(yaml: &str) -> bool {
    if yaml.is_empty() {
        return true;
    }
    if yaml.trim().is_empty() {
        return false;
    }
    let mut saw_key = false;
    let mut in_block = false;
    for raw_line in yaml.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if !saw_key {
                return false;
            }
            continue;
        }
        if trimmed.starts_with("- ") || trimmed == "-" {
            if !saw_key {
                return false;
            }
            continue;
        }
        if trimmed.starts_with('#') {
            // Markdown headings like `# Heading` also start with `#`; only treat as YAML comment when keys exist.
            continue;
        }
        if in_block {
            in_block = false;
        }
        let Some(colon) = line.find(':') else {
            return false;
        };
        let key = line[..colon].trim();
        let after = &line[colon + 1..];
        let valid_key = !key.is_empty()
            && ((key.starts_with('"') && key.ends_with('"'))
                || (key.starts_with('\'') && key.ends_with('\''))
                || !key.chars().any(|c| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ':' | '#' | '[' | ']' | '{' | '}' | ',' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`'
                        )
                }));
        if !valid_key || (!after.is_empty() && !after.starts_with([' ', '\t'])) {
            return false;
        }
        saw_key = true;
        if is_block_scalar_indicator(after.trim()) {
            in_block = true;
        }
    }
    saw_key
}

/// Split optional leading YAML frontmatter (`---` on line 1, closing `---` or `...` on its own line).
/// Returns `(Option<yaml_block_text>, body_slice, frontmatter_line_count, eol)`.
pub fn split_frontmatter(raw: &str) -> (Option<&str>, &str, usize, &'static str) {
    let eol = detect_eol(raw);
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let first_line_end = match stripped.find('\n') {
        Some(idx) => idx,
        None => return (None, stripped, 0, eol),
    };
    let first_line = stripped[..first_line_end].trim_end_matches(['\r', ' ', '\t']);
    if first_line != "---" {
        return (None, stripped, 0, eol);
    }

    let mut pos = first_line_end + 1;
    let yaml_start = pos;
    let mut lines = 1usize;
    while pos <= stripped.len() {
        let rest = &stripped[pos..];
        let (line_raw, next_pos) = match rest.find('\n') {
            Some(i) => (&rest[..i], pos + i + 1),
            None => (rest, stripped.len() + 1),
        };
        lines += 1;
        let trimmed = line_raw.trim_end_matches(['\r', ' ', '\t']);
        if trimmed == "---" || trimmed == "..." {
            let yaml_block = &stripped[yaml_start..pos];
            if !looks_like_yaml_frontmatter(yaml_block) {
                return (None, stripped, 0, eol);
            }
            let body = if next_pos <= stripped.len() { &stripped[next_pos..] } else { "" };
            return (Some(yaml_block), body, lines, eol);
        }
        if next_pos > stripped.len() {
            break;
        }
        pos = next_pos;
    }
    (None, stripped, 0, eol)
}

/// Parse a simple Obsidian-compatible YAML frontmatter block into a JSON object map.
pub fn parse_yaml_map(yaml: &str) -> Map<String, Value> {
    let mut map = Map::new();
    let lines: Vec<&str> = yaml.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        // Top-level key: value (no leading indentation)
        if line.starts_with(' ') || line.starts_with('\t') {
            i += 1;
            continue;
        }
        let Some(colon) = line.find(':') else {
            i += 1;
            continue;
        };
        let key = line[..colon].trim().trim_matches('"').trim_matches('\'').to_string();
        if key.is_empty() {
            i += 1;
            continue;
        }
        let val_part = line[colon + 1..].trim();
        if is_block_scalar_indicator(val_part) {
            let mut body_lines: Vec<&str> = Vec::new();
            let mut j = i + 1;
            let mut base_indent: Option<usize> = None;
            while j < lines.len() {
                let sub = lines[j];
                if sub.trim().is_empty() {
                    body_lines.push("");
                    j += 1;
                    continue;
                }
                let indent = sub.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
                if indent == 0 {
                    break;
                }
                let bi = *base_indent.get_or_insert(indent);
                let cut = indent.min(bi);
                body_lines.push(&sub[cut..]);
                j += 1;
            }
            while body_lines.last().is_some_and(|l| l.is_empty()) {
                body_lines.pop();
            }
            let joined = if val_part.starts_with('>') {
                body_lines.join(" ")
            } else {
                body_lines.join("\n")
            };
            map.insert(key, Value::String(joined));
            i = j;
            continue;
        }
        if val_part.is_empty() {
            // Look ahead for block list (`- item`) or indented lines
            let mut list_items: Vec<Value> = Vec::new();
            let mut j = i + 1;
            let mut saw_list = false;
            while j < lines.len() {
                let sub = lines[j];
                let sub_trim = sub.trim();
                if sub_trim.is_empty() || sub_trim.starts_with('#') {
                    j += 1;
                    continue;
                }
                if !sub.starts_with(' ') && !sub.starts_with('\t') && !sub_trim.starts_with("- ") && sub_trim != "-" {
                    break;
                }
                if let Some(item_rest) = sub_trim.strip_prefix("- ") {
                    saw_list = true;
                    list_items.push(parse_yaml_scalar(item_rest.trim()));
                } else if sub_trim == "-" {
                    saw_list = true;
                    list_items.push(Value::String(String::new()));
                }
                j += 1;
            }
            if saw_list {
                map.insert(key, Value::Array(list_items));
            } else {
                map.insert(key, Value::Null);
            }
            i = j;
            continue;
        }
        if val_part.starts_with('[') && val_part.ends_with(']') {
            let inner = &val_part[1..val_part.len() - 1];
            let arr = split_inline_yaml_list(inner)
                .into_iter()
                .map(|s| parse_yaml_scalar(&s))
                .collect();
            map.insert(key, Value::Array(arr));
        } else {
            map.insert(key, parse_yaml_scalar(val_part));
        }
        i += 1;
    }
    map
}

fn split_inline_yaml_list(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                escaped = true;
                cur.push(ch);
            } else if ch == q {
                quote = None;
                cur.push(ch);
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            cur.push(ch);
        } else if ch == ',' {
            let t = cur.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let t = cur.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    out
}

fn is_block_scalar_indicator(val_part: &str) -> bool {
    let head = val_part.split(" #").next().unwrap_or(val_part).trim();
    let Some(rest) = head.strip_prefix('|').or_else(|| head.strip_prefix('>')) else {
        return false;
    };
    rest.chars().all(|c| matches!(c, '-' | '+' | '1'..='9'))
}

/// Validate a YAML frontmatter property key to prevent frontmatter injection or delimiter truncation.
pub fn is_valid_yaml_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 128 {
        return false;
    }
    if key == "---" || key == "..." {
        return false;
    }
    if key.starts_with(char::is_whitespace) || key.ends_with(char::is_whitespace) {
        return false;
    }
    if let Some(first) = key.chars().next() {
        if matches!(first, '#' | '-' | '?' | '[' | '{' | '*' | '&' | '!' | '@' | '%' | '|' | '>' | '\'' | '"' | ',') {
            return false;
        }
    }
    !key.chars().any(|c| c.is_control() || matches!(c, ':' | '\n' | '\r' | '#' | '[' | ']' | '{' | '}'))
}

/// Validate all keys in a property patch map, returning the first invalid key if any.
pub fn validate_property_keys(props: &Map<String, Value>) -> Result<(), String> {
    for k in props.keys() {
        if !is_valid_yaml_key(k) {
            return Err(format!("Invalid YAML property key: {k:?}"));
        }
    }
    Ok(())
}

fn unescape_double_quoted_yaml(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('0') => out.push('\0'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_yaml_scalar(s: &str) -> Value {
    let t = s.trim();
    if t.is_empty() || t == "null" || t == "~" {
        return Value::Null;
    }
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        let inner = &t[1..t.len() - 1];
        if t.starts_with('"') {
            return Value::String(unescape_double_quoted_yaml(inner));
        }
        return Value::String(inner.replace("''", "'"));
    }
    // Strip trailing inline comment (` # ...`) on unquoted scalars
    let unquoted = match t.find(" #") {
        Some(idx) => t[..idx].trim(),
        None => t,
    };
    if unquoted.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if unquoted.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if let Ok(n) = unquoted.parse::<i64>() {
        return Value::Number(Number::from(n));
    }
    if let Ok(f) = unquoted.parse::<f64>() {
        if let Some(n) = Number::from_f64(f) {
            return Value::Number(n);
        }
    }
    Value::String(unquoted.to_string())
}

fn format_yaml_scalar(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let needs_quote = s.is_empty()
                || s.starts_with(char::is_whitespace)
                || s.ends_with(char::is_whitespace)
                || s.contains('\n')
                || s.contains('\r')
                || s.contains(':')
                || s.contains('#')
                || s.contains('"')
                || s.contains('[')
                || s.contains(']')
                || s.contains('{')
                || s.contains('}')
                || s.chars().any(|c| c.is_control())
                || matches!(
                    s.chars().next(),
                    Some('-' | '?' | '*' | '&' | '!' | '@' | '\'' | '%' | '|' | '>' | ',' | '`')
                )
                || s.eq_ignore_ascii_case("true")
                || s.eq_ignore_ascii_case("false")
                || s.eq_ignore_ascii_case("null")
                || s == "~"
                || s == "---"
                || s == "..."
                || s.parse::<i64>().is_ok()
                || s.parse::<f64>().is_ok();
            if needs_quote {
                let esc = s
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\r', "\\r")
                    .replace('\n', "\\n");
                format!("\"{esc}\"")
            } else {
                s.clone()
            }
        }
        other => {
            let s = other.to_string();
            let esc = s
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\r', "\\r")
                .replace('\n', "\\n");
            format!("\"{esc}\"")
        }
    }
}

fn format_yaml_entry(key: &str, val: &Value, eol: &str) -> String {
    if !is_valid_yaml_key(key) {
        return String::new();
    }
    match val {
        Value::Array(items) => {
            if items.is_empty() {
                format!("{key}: []{eol}")
            } else {
                let mut out = format!("{key}:{eol}");
                for it in items {
                    out.push_str(&format!("  - {}{eol}", format_yaml_scalar(it)));
                }
                out
            }
        }
        _ => format!("{key}: {}{eol}", format_yaml_scalar(val)),
    }
}

/// Losslessly update YAML frontmatter keys while preserving untouched custom keys, comments, and ordering.
/// Any key in `desired` with `Value::Null` is deleted; keys present in the existing frontmatter that are also
/// in `desired` are updated in place; keys removed from `desired` (when `full_replace == true`) are deleted;
/// keys absent from existing frontmatter are appended cleanly.
pub fn apply_properties(raw: &str, desired: &Map<String, Value>, full_replace: bool) -> String {
    let (existing_yaml, body, _fm_lines, eol) = split_frontmatter(raw);
    let existing_parsed = existing_yaml.map(parse_yaml_map).unwrap_or_default();

    // Build final effective map to know whether frontmatter becomes completely empty
    let mut final_map = if full_replace {
        Map::new()
    } else {
        existing_parsed.clone()
    };
    for (k, v) in desired {
        if !is_valid_yaml_key(k) {
            continue;
        }
        if v.is_null() {
            final_map.remove(k);
        } else {
            final_map.insert(k.clone(), v.clone());
        }
    }

    if final_map.is_empty() {
        return body.to_string();
    }

    // If no existing frontmatter, serialize cleanly in deterministic order
    let Some(yaml_src) = existing_yaml else {
        let mut out = format!("---{eol}");
        for (k, v) in &final_map {
            out.push_str(&format_yaml_entry(k, v, eol));
        }
        out.push_str(&format!("---{eol}"));
        out.push_str(body);
        return out;
    };

    // Walk original YAML top-level blocks so comments and untouched keys stay verbatim
    let lines: Vec<&str> = yaml_src.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut out = format!("---{eol}");
    let mut written_keys: BTreeSet<String> = BTreeSet::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with(' ') || line.starts_with('\t') {
            out.push_str(line);
            out.push_str(eol);
            i += 1;
            continue;
        }
        let Some(colon) = line.find(':') else {
            out.push_str(line);
            out.push_str(eol);
            i += 1;
            continue;
        };
        let key = line[..colon].trim().trim_matches('"').trim_matches('\'').to_string();
        // Find extent of this key's block (following indented lines, block scalars, or `- ` list lines),
        // without swallowing trailing comments or blank lines that belong before the next key.
        let mut j = i + 1;
        let val_rest = line[colon + 1..].trim();
        let is_block_scalar = is_block_scalar_indicator(val_rest);
        if val_rest.is_empty() || is_block_scalar {
            let mut last_content = i + 1;
            while j < lines.len() {
                let sub = lines[j];
                let st = sub.trim();
                if st.is_empty() {
                    j += 1;
                    continue;
                }
                let indented = sub.starts_with(' ') || sub.starts_with('\t');
                if is_block_scalar {
                    if !indented {
                        break;
                    }
                    j += 1;
                    last_content = j;
                } else {
                    if st.starts_with('#') {
                        // Top-level comment belongs to the following key unless more list/indented items appear below
                        if !indented {
                            j += 1;
                            continue;
                        }
                        j += 1;
                        continue;
                    }
                    if !indented && !st.starts_with("- ") && st != "-" {
                        break;
                    }
                    j += 1;
                    last_content = j;
                }
            }
            j = last_content;
        }
        // Check if this key is kept, updated, or removed
        if let Some(new_val) = final_map.get(&key) {
            let unchanged = existing_parsed.get(&key) == Some(new_val);
            if unchanged {
                for l in &lines[i..j] {
                    out.push_str(l);
                    out.push_str(eol);
                }
            } else {
                out.push_str(&format_yaml_entry(&key, new_val, eol));
            }
            written_keys.insert(key);
        }
        i = j;
    }

    // Append newly added keys
    for (k, v) in &final_map {
        if !written_keys.contains(k) {
            out.push_str(&format_yaml_entry(k, v, eol));
        }
    }
    out.push_str(&format!("---{eol}"));
    out.push_str(body);
    out
}

pub fn parse_doc(raw: &str) -> ParsedDoc {
    let (yaml, body, fm_lines, eol) = split_frontmatter(raw);
    let properties = yaml.map(parse_yaml_map).unwrap_or_default();
    ParsedDoc {
        properties,
        body: body.to_string(),
        frontmatter_lines: fm_lines,
        eol,
    }
}

/// Extract normalized string property.
pub fn prop_string(props: &Map<String, Value>, key: &str) -> Option<String> {
    match props.get(key) {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

pub fn prop_bool(props: &Map<String, Value>, key: &str) -> bool {
    matches!(props.get(key), Some(Value::Bool(true)))
}

pub fn prop_tags(props: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    match props.get("tags").or_else(|| props.get("tag")) {
        Some(Value::Array(arr)) => {
            for v in arr {
                if let Value::String(s) = v {
                    for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
                        let clean = part.trim().trim_start_matches('#');
                        if !clean.is_empty() && !out.iter().any(|x: &String| x == clean) {
                            out.push(clean.to_string());
                        }
                    }
                }
            }
        }
        Some(Value::String(s)) => {
            for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
                let clean = part.trim().trim_start_matches('#');
                if !clean.is_empty() && !out.iter().any(|x: &String| x == clean) {
                    out.push(clean.to_string());
                }
            }
        }
        _ => {}
    }
    out
}

/// Extract normalized Obsidian frontmatter `aliases` / `alias` values.
pub fn prop_aliases(props: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |raw: &str| {
        let clean = raw.trim();
        if !clean.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(clean)) {
            out.push(clean.to_string());
        }
    };
    for key in ["aliases", "alias"] {
        match props.get(key) {
            Some(Value::Array(arr)) => {
                for v in arr {
                    if let Value::String(s) = v {
                        push(s);
                    }
                }
            }
            Some(Value::String(s)) => {
                for part in s.split([',', ';']) {
                    push(part);
                }
            }
            _ => {}
        }
    }
    out
}

pub fn normalize_status(s: Option<String>) -> Option<String> {
    let s = s?.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    match s.as_str() {
        "todo" | "backlog" | "open" => Some("todo".into()),
        "in_progress" | "doing" | "active" => Some("in_progress".into()),
        "in_review" | "review" | "reviewing" => Some("in_review".into()),
        "done" | "completed" | "closed" => Some("done".into()),
        "archived" | "cancelled" | "canceled" => Some("archived".into()),
        _ => None,
    }
}

pub fn normalize_priority(s: Option<String>) -> Option<String> {
    let s = s?.trim().to_ascii_lowercase();
    match s.as_str() {
        "low" | "p3" => Some("low".into()),
        "medium" | "med" | "normal" | "p2" => Some("medium".into()),
        "high" | "urgent" | "p0" | "p1" => Some("high".into()),
        _ => None,
    }
}

/// Parse ATX headings (`#` .. `######`) outside fenced code blocks.
pub fn parse_outline(body: &str, frontmatter_lines: usize) -> Vec<OutlineHeading> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for (idx, line) in body.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                continue;
            }
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let text = rest.trim().trim_end_matches('#').trim();
                if !text.is_empty() {
                    out.push(OutlineHeading {
                        level: hashes as u8,
                        text: text.to_string(),
                        line: frontmatter_lines + idx + 1,
                    });
                }
            }
        }
    }
    out
}

fn fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

/// Count Markdown task checkboxes (`- [ ]`, `* [x]`, `1. [X]`) outside fenced code blocks.
pub fn count_checks(body: &str) -> (usize, usize) {
    let mut done = 0usize;
    let mut total = 0usize;
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                continue;
            }
        }
        if in_fence {
            continue;
        }
        if let Some(checked) = parse_checkbox_line(line) {
            total += 1;
            if checked {
                done += 1;
            }
        }
    }
    (done, total)
}

fn checkbox_box_offset(line: &str) -> Option<(usize, bool)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    // Allow optional blockquote prefixes (`> - [ ]`) matching Read Mode checkbox rendering
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'>' {
            i += 1;
            continue;
        }
        break;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'-' || bytes[i] == b'*' || bytes[i] == b'+' {
        i += 1;
    } else if bytes[i].is_ascii_digit() {
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b')') {
            i += 1;
        } else {
            return None;
        }
    } else {
        return None;
    }
    if i >= bytes.len() || (bytes[i] != b' ' && bytes[i] != b'\t') {
        return None;
    }
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if i + 3 <= bytes.len() && bytes[i] == b'[' && bytes[i + 2] == b']' {
        let mark = bytes[i + 1];
        if mark == b' ' {
            return Some((i + 1, false));
        }
        if mark == b'x' || mark == b'X' {
            return Some((i + 1, true));
        }
    }
    None
}

pub fn parse_checkbox_line(line: &str) -> Option<bool> {
    checkbox_box_offset(line).map(|(_, checked)| checked)
}

/// Toggle a Markdown checkbox at 1-based file line number. Returns updated raw text if matched.
pub fn toggle_check_at_line(raw: &str, line_1based: usize, checked: bool) -> Option<String> {
    if line_1based == 0 {
        return None;
    }
    let eol = detect_eol(raw);
    let has_trailing_nl = raw.ends_with('\n');
    let mut lines: Vec<String> = raw.lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
    let idx = line_1based - 1;
    let line = lines.get_mut(idx)?;
    let (mark_pos, _cur) = checkbox_box_offset(line)?;
    let replacement = if checked { "x" } else { " " };
    line.replace_range(mark_pos..mark_pos + 1, replacement);
    let mut out = lines.join(eol);
    if has_trailing_nl {
        out.push_str(eol);
    }
    Some(out)
}

/// Toggle the first checkbox matching substring `match_text` (for AI MCP convenience).
pub fn toggle_check_by_text(raw: &str, match_text: &str, checked: bool) -> Option<(String, usize)> {
    let needle = match_text.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let (_, _, fm_lines, _) = split_frontmatter(raw);
    for (idx, line) in raw.lines().enumerate() {
        if idx < fm_lines {
            continue;
        }
        if parse_checkbox_line(line).is_some() && line.to_lowercase().contains(&needle) {
            let line_no = idx + 1;
            let updated = toggle_check_at_line(raw, line_no, checked)?;
            return Some((updated, line_no));
        }
    }
    None
}

fn split_target_fragment(target_and_head: &str) -> (&str, Option<String>, Option<String>) {
    match target_and_head.split_once('#') {
        Some((t, frag)) => {
            let clean_t = t.trim();
            let clean_f = frag.trim();
            if let Some(bid) = clean_f.strip_prefix('^') {
                let b = bid.trim();
                (
                    clean_t,
                    None,
                    if b.is_empty() { None } else { Some(b.to_string()) },
                )
            } else {
                (
                    clean_t,
                    if clean_f.is_empty() {
                        None
                    } else {
                        Some(clean_f.to_string())
                    },
                    None,
                )
            }
        }
        None => (target_and_head.trim(), None, None),
    }
}

/// Extract clean single-line snippet and multi-line paragraph context around `body_idx` (0-based in `body_lines`).
pub fn extract_line_context(body_lines: &[&str], body_idx: usize) -> (String, String) {
    let cur = body_lines
        .get(body_idx)
        .copied()
        .unwrap_or("")
        .trim_end_matches('\r')
        .trim();
    let snippet: String = cur.chars().take(180).collect();
    let snippet = if cur.chars().count() > 180 {
        format!("{snippet}...")
    } else {
        snippet
    };

    let mut ctx_lines: Vec<&str> = Vec::new();
    if body_idx > 0 {
        let prev = body_lines[body_idx - 1].trim_end_matches('\r').trim();
        if !prev.is_empty() && !prev.starts_with("```") && !prev.starts_with("~~~") {
            ctx_lines.push(prev);
        }
    }
    if !cur.is_empty() {
        ctx_lines.push(cur);
    }
    if body_idx + 1 < body_lines.len() {
        let next = body_lines[body_idx + 1].trim_end_matches('\r').trim();
        if !next.is_empty() && !next.starts_with("```") && !next.starts_with("~~~") {
            ctx_lines.push(next);
        }
    }
    let joined = ctx_lines.join("\n");
    let context: String = joined.chars().take(360).collect();
    let context = if joined.chars().count() > 360 {
        format!("{context}...")
    } else {
        context
    };
    (snippet, context)
}

/// Parse `[[target]]`, `[[target|alias]]`, `[[target#heading]]`, `[[target#^block]]`, and `![[target]]`
/// skipping fenced code blocks and inline code spans.
/// Embeds `![[file.png]]` for binary assets are skipped as note links, while `![[Other Note]]` is included.
pub fn parse_wikilinks(body: &str, frontmatter_lines: usize) -> Vec<OutlinkRef> {
    parse_wikilinks_with_contexts(body, frontmatter_lines)
        .into_iter()
        .map(|(link, _, _)| link)
        .collect()
}

/// Same as [`parse_wikilinks`] while also returning `(line_snippet, paragraph_context)` for each outlink.
pub fn parse_wikilinks_with_contexts(
    body: &str,
    frontmatter_lines: usize,
) -> Vec<(OutlinkRef, String, String)> {
    let body_lines: Vec<&str> = body.lines().collect();
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for (idx, line) in body_lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                continue;
            }
        }
        if in_fence {
            continue;
        }
        let cleaned = strip_inline_code(line);
        let bytes = cleaned.as_bytes();
        let mut i = 0;
        while i + 3 < bytes.len() {
            if bytes[i] == b'[' && bytes[i + 1] == b'[' {
                let is_embed = i > 0 && bytes[i - 1] == b'!';
                if let Some(rel_end) = cleaned[i + 2..].find("]]") {
                    let inner = &cleaned[i + 2..i + 2 + rel_end];
                    if !inner.is_empty() && !inner.contains('[') && !inner.contains('\n') {
                        let (target_and_head, alias) = match inner.split_once('|') {
                            Some((l, r)) => (
                                l.trim(),
                                Some(r.trim().to_string()).filter(|s| !s.is_empty()),
                            ),
                            None => (inner.trim(), None),
                        };
                        let (target, heading, block_id) = split_target_fragment(target_and_head);
                        let skip_asset = is_embed && looks_like_binary_asset(target);
                        if !target.is_empty() && !skip_asset {
                            let (snippet, context) = extract_line_context(&body_lines, idx);
                            out.push((
                                OutlinkRef {
                                    raw: if is_embed {
                                        format!("![[{inner}]]")
                                    } else {
                                        format!("[[{inner}]]")
                                    },
                                    target: target.to_string(),
                                    alias,
                                    heading,
                                    block_id,
                                    is_embed,
                                    in_frontmatter: false,
                                    resolved_path: None,
                                    line: frontmatter_lines + idx + 1,
                                },
                                snippet,
                                context,
                            ));
                        }
                    }
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            }
            i += 1;
        }
    }
    out
}

fn find_yaml_key_line(raw: &str, key: &str, frontmatter_lines: usize) -> usize {
    if frontmatter_lines == 0 {
        return 1;
    }
    for (idx, line) in raw.lines().take(frontmatter_lines).enumerate() {
        if idx == 0 {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some(colon) = line.find(':') {
            let k = line[..colon].trim().trim_matches('"').trim_matches('\'');
            if k == key {
                return idx + 1;
            }
        }
    }
    1
}

/// Extract quoted `[[wikilinks]]` stored inside YAML frontmatter property values
/// (excluding `aliases`, `alias`, and `title`) so they participate in outlinks, backlinks, and graph.
pub fn parse_frontmatter_wikilinks(
    raw: &str,
    props: &Map<String, Value>,
    frontmatter_lines: usize,
) -> Vec<(OutlinkRef, String, String)> {
    let mut out = Vec::new();
    let mut scan_str = |key: &str, val: &str, line_no: usize| {
        let bytes = val.as_bytes();
        let mut i = 0;
        while i + 3 < bytes.len() {
            if bytes[i] == b'[' && bytes[i + 1] == b'[' {
                let is_embed = i > 0 && bytes[i - 1] == b'!';
                if let Some(rel_end) = val[i + 2..].find("]]") {
                    let inner = &val[i + 2..i + 2 + rel_end];
                    if !inner.is_empty() && !inner.contains('[') && !inner.contains('\n') {
                        let (target_and_head, alias) = match inner.split_once('|') {
                            Some((l, r)) => (
                                l.trim(),
                                Some(r.trim().to_string()).filter(|s| !s.is_empty()),
                            ),
                            None => (inner.trim(), None),
                        };
                        let (target, heading, block_id) = split_target_fragment(target_and_head);
                        let skip_asset = is_embed && looks_like_binary_asset(target);
                        if !target.is_empty() && !skip_asset {
                            let raw_link = if is_embed {
                                format!("![[{inner}]]")
                            } else {
                                format!("[[{inner}]]")
                            };
                            let snip = format!("{key}: {raw_link}");
                            out.push((
                                OutlinkRef {
                                    raw: raw_link,
                                    target: target.to_string(),
                                    alias,
                                    heading,
                                    block_id,
                                    is_embed,
                                    in_frontmatter: true,
                                    resolved_path: None,
                                    line: line_no,
                                },
                                snip.clone(),
                                snip,
                            ));
                        }
                    }
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            }
            i += 1;
        }
    };

    for (k, v) in props {
        if matches!(k.to_ascii_lowercase().as_str(), "aliases" | "alias" | "title") {
            continue;
        }
        let line_no = find_yaml_key_line(raw, k, frontmatter_lines);
        match v {
            Value::String(s) => scan_str(k, s, line_no),
            Value::Array(items) => {
                for it in items {
                    if let Value::String(s) = it {
                        scan_str(k, s, line_no);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Extract trailing Obsidian block ID (`^block-id`) from a Markdown line.
/// Returns `(prefix_without_id, block_id)` when a valid trailing `^id` is present.
pub fn extract_trailing_block_id(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_end_matches(['\r', ' ', '\t']);
    if trimmed.is_empty() {
        return None;
    }
    let caret_pos = trimmed.rfind('^')?;
    let id = &trimmed[caret_pos + 1..];
    if id.is_empty() || id.len() > 64 {
        return None;
    }
    let mut chars = id.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    // Caret must either start the line (standalone block ID after fence/table) or be preceded by whitespace.
    let prefix = &trimmed[..caret_pos];
    if prefix.is_empty() || prefix.ends_with([' ', '\t']) {
        Some((prefix.trim_end_matches([' ', '\t']), id))
    } else {
        None
    }
}

/// Parse Obsidian `^block-id` anchors outside fenced code blocks and compute each block's 1-based line span.
pub fn parse_blocks(body: &str, frontmatter_lines: usize) -> Vec<NoteBlock> {
    let lines: Vec<&str> = body.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut blocks = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut last_fence_span: Option<(usize, usize)> = None;
    let mut cur_fence_start = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                cur_fence_start = idx;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                last_fence_span = Some((cur_fence_start, idx));
                continue;
            }
        }
        if in_fence {
            continue;
        }
        if let Some((prefix, id)) = extract_trailing_block_id(line) {
            let id_key = id.to_ascii_lowercase();
            if !seen_ids.insert(id_key) {
                continue;
            }
            let mut start_idx = idx;
            let mut end_idx = idx;
            let preview_src: String;

            if prefix.is_empty() && idx > 0 {
                // Standalone `^id` line immediately below a fenced code block, table, blockquote, or paragraph
                let prev_idx = idx - 1;
                if let Some((fs, fe)) = last_fence_span.filter(|(_, fe)| *fe == prev_idx) {
                    start_idx = fs;
                    end_idx = idx;
                    preview_src = lines[fs..=fe]
                        .iter()
                        .skip(1)
                        .take(2)
                        .map(|s| s.trim())
                        .collect::<Vec<_>>()
                        .join(" ");
                } else if !lines[prev_idx].trim().is_empty() {
                    start_idx = backtrack_block_start(&lines, prev_idx);
                    end_idx = idx;
                    preview_src = lines[start_idx..=prev_idx]
                        .iter()
                        .map(|s| s.trim())
                        .collect::<Vec<_>>()
                        .join(" ");
                } else {
                    preview_src = format!("^{id}");
                }
            } else {
                let t = prefix.trim_start();
                let is_list_item = t.starts_with("- ")
                    || t.starts_with("* ")
                    || t.starts_with("+ ")
                    || (t.as_bytes().first().is_some_and(u8::is_ascii_digit)
                        && t.contains(". "));
                let is_heading = t.starts_with('#');
                if !is_list_item && !is_heading {
                    start_idx = backtrack_block_start(&lines, idx);
                }
                preview_src = if start_idx == idx {
                    prefix.trim().to_string()
                } else {
                    let mut parts: Vec<&str> = lines[start_idx..idx]
                        .iter()
                        .map(|s| s.trim())
                        .collect();
                    parts.push(prefix.trim());
                    parts.join(" ")
                };
            }

            let clean_preview = preview_src
                .trim_start_matches(['#', '>', '-', '*', '+'])
                .trim();
            let mut preview: String = clean_preview.chars().take(120).collect();
            if clean_preview.chars().count() > 120 {
                preview.push_str("...");
            }
            blocks.push(NoteBlock {
                id: id.to_string(),
                start_line: frontmatter_lines + start_idx + 1,
                end_line: frontmatter_lines + end_idx + 1,
                preview,
            });
        }
    }
    blocks
}

fn backtrack_block_start(lines: &[&str], idx: usize) -> usize {
    let cur_trim = lines[idx].trim_start();
    let is_quote = cur_trim.starts_with('>');
    let is_table = cur_trim.starts_with('|');
    let mut s = idx;
    while s > 0 {
        let prev = lines[s - 1].trim_start();
        if prev.is_empty() || prev.starts_with('#') || prev.starts_with("```") || prev.starts_with("~~~") {
            break;
        }
        if is_quote {
            if !prev.starts_with('>') {
                break;
            }
        } else if is_table {
            if !prev.starts_with('|') {
                break;
            }
        } else if prev.starts_with('>') || prev.starts_with('|') || prev == "---" || prev == "***" {
            break;
        }
        s -= 1;
    }
    s
}

/// List existing `^block-id` blocks plus unindexed body lines eligible for auto-stamping via `notes.ensureBlockId`.
pub fn extract_anchor_candidates(
    body: &str,
    frontmatter_lines: usize,
    existing_blocks: &[NoteBlock],
) -> Vec<AnchorCandidate> {
    let mut out: Vec<AnchorCandidate> = existing_blocks
        .iter()
        .map(|b| AnchorCandidate {
            block_id: Some(b.id.clone()),
            line: b.end_line,
            preview: b.preview.clone(),
        })
        .collect();
    let covered_lines: HashSet<usize> = existing_blocks
        .iter()
        .flat_map(|b| b.start_line..=b.end_line)
        .collect();

    let mut in_fence = false;
    let mut in_math = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut unindexed = 0usize;

    for (idx, line) in body.lines().enumerate() {
        let trimmed = line.trim();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                continue;
            }
        }
        if !in_fence && trimmed == "$$" {
            in_math = !in_math;
            continue;
        }
        let is_single_math = trimmed.starts_with("$$") && trimmed.ends_with("$$") && trimmed.len() >= 4;
        let is_table_row = trimmed.starts_with('|') || (trimmed.ends_with('|') && trimmed.contains('|'));
        if in_fence
            || in_math
            || is_single_math
            || is_table_row
            || trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed == "---"
            || trimmed == "***"
        {
            continue;
        }
        let line_1 = frontmatter_lines + idx + 1;
        if covered_lines.contains(&line_1) {
            continue;
        }
        let clean = trimmed
            .trim_start_matches(['>', '-', '*', '+'])
            .trim()
            .trim_start_matches("[ ] ")
            .trim_start_matches("[x] ")
            .trim_start_matches("[X] ")
            .trim();
        if clean.chars().count() < 2 {
            continue;
        }
        let mut preview: String = clean.chars().take(100).collect();
        if clean.chars().count() > 100 {
            preview.push_str("...");
        }
        out.push(AnchorCandidate {
            block_id: None,
            line: line_1,
            preview,
        });
        unindexed += 1;
        if unindexed >= 50 {
            break;
        }
    }
    out
}

/// Ensure a Markdown body line has a trailing `^block-id`. If already present, returns the existing ID unchanged.
/// Otherwise generates a unique 6-char hex ID and appends ` ^<id>` cleanly while preserving EOL & trailing newline.
pub fn append_block_id_to_line(raw: &str, line_1based: usize) -> Option<(String, String)> {
    if line_1based == 0 {
        return None;
    }
    let (_, body, fm_lines, eol) = split_frontmatter(raw);
    if line_1based <= fm_lines {
        return None;
    }
    let has_trailing = raw.ends_with('\n');
    let mut lines: Vec<String> = raw
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();
    let idx = line_1based - 1;
    let target_line = lines.get(idx)?.clone();
    let target_trim = target_line.trim();
    if target_trim.is_empty()
        || target_trim == "$$"
        || (target_trim.starts_with("$$") && target_trim.ends_with("$$") && target_trim.len() >= 4)
        || target_trim.starts_with('|')
        || (target_trim.ends_with('|') && target_trim.contains('|'))
    {
        return None;
    }

    // Refuse lines inside fenced code blocks or display math blocks (`$$ ... $$`)
    let mut in_fence = false;
    let mut in_math = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    for (i, l) in lines.iter().enumerate().skip(fm_lines) {
        let trimmed = l.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                if i == idx {
                    return None;
                }
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                if i == idx {
                    return None;
                }
                continue;
            }
        }
        if !in_fence && l.trim() == "$$" {
            in_math = !in_math;
            if i == idx {
                return None;
            }
            continue;
        }
        if i == idx {
            if in_fence || in_math {
                return None;
            }
            break;
        }
    }

    if let Some((_, existing_id)) = extract_trailing_block_id(&target_line) {
        return Some((raw.to_string(), existing_id.to_string()));
    }

    let existing_ids: HashSet<String> = parse_blocks(body, fm_lines)
        .into_iter()
        .map(|b| b.id.to_ascii_lowercase())
        .collect();
    let mut new_id = String::new();
    for _ in 0..16 {
        let cand: String = uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(6)
            .collect();
        if !existing_ids.contains(&cand) {
            new_id = cand;
            break;
        }
    }
    if new_id.is_empty() {
        new_id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    }

    lines[idx] = format!("{} ^{new_id}", target_line.trim_end_matches([' ', '\t']));
    let mut out = lines.join(eol);
    if has_trailing {
        out.push_str(eol);
    }
    Some((out, new_id))
}

fn looks_like_code_ref(candidate: &str) -> bool {
    let clean = candidate.trim().trim_matches(['`', '"', '\'']);
    if clean.is_empty()
        || clean.contains(' ')
        || clean.starts_with("http://")
        || clean.starts_with("https://")
        || clean.starts_with("file://")
        || clean.starts_with("yi-note://")
        || !clean.contains('/')
    {
        return false;
    }
    let path_part = clean
        .split('#')
        .next()
        .unwrap_or(clean)
        .split(':')
        .next()
        .unwrap_or(clean);
    let lower = path_part.to_ascii_lowercase();
    [
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".go", ".java", ".kt", ".swift",
        ".c", ".cc", ".cpp", ".h", ".hpp", ".cs", ".rb", ".php", ".css", ".scss", ".sql", ".sh",
        ".toml", ".yaml", ".yml", ".json",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Extract external web URLs, `file://` URIs, and engineering source code path references from YAML & body.
pub fn parse_external_links(
    raw: &str,
    body: &str,
    props: &Map<String, Value>,
    frontmatter_lines: usize,
) -> Vec<ExternalLinkRef> {
    static MD_LINK_RE: OnceLock<Regex> = OnceLock::new();
    static BARE_URL_RE: OnceLock<Regex> = OnceLock::new();
    static CODE_REF_RE: OnceLock<Regex> = OnceLock::new();

    let md_link_re = MD_LINK_RE.get_or_init(|| {
        Regex::new(r"\[([^\]]+)\]\((https?://[^)\s]+|file://[^)\s]+)\)").unwrap()
    });
    let bare_url_re = BARE_URL_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(https?://[^\s<>()\[\]]+|file://[^\s<>()\[\]]+)").unwrap()
    });
    let code_ref_re = CODE_REF_RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s(`])([A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+\.(?:rs|tsx?|jsx?|mjs|py|go|java|kt|swift|c|cc|cpp|h|hpp|cs|rb|css|sql|sh|toml|ya?ml|json)(?:#L\d+(?:-L?\d+)?|:\d+)?)\b").unwrap()
    });

    let mut out: Vec<ExternalLinkRef> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut push = |kind: &str, target: &str, label: Option<String>, line: Option<usize>, in_fm: bool| -> usize {
        if out.len() >= 100 {
            return out.len();
        }
        let trimmed = target.trim_end_matches([',', '.', ';', ')', ']', '`', '\'', '"']);
        if trimmed.is_empty() {
            return out.len();
        }
        if seen.insert((kind.to_string(), trimmed.to_string())) {
            out.push(ExternalLinkRef {
                kind: kind.to_string(),
                target: trimmed.to_string(),
                label,
                line,
                in_frontmatter: in_fm,
            });
        }
        out.len()
    };

    // 1. Frontmatter properties
    for (k, v) in props {
        let line_no = Some(find_yaml_key_line(raw, k, frontmatter_lines));
        let mut inspect_val = |s: &str| {
            let t = s.trim();
            if t.starts_with("http://") || t.starts_with("https://") {
                push("web", t, Some(k.clone()), line_no, true);
            } else if t.starts_with("file://") {
                push("file", t, Some(k.clone()), line_no, true);
            } else if looks_like_code_ref(t) {
                push("code", t, Some(k.clone()), line_no, true);
            }
        };
        match v {
            Value::String(s) => inspect_val(s),
            Value::Array(items) => {
                for it in items {
                    if let Value::String(s) = it {
                        inspect_val(s);
                    }
                }
            }
            _ => {}
        }
    }

    // 2. Body lines (skipping fenced code blocks)
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    for (idx, line) in body.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                continue;
            }
        }
        if in_fence {
            continue;
        }
        let line_no = Some(frontmatter_lines + idx + 1);
        let cleaned = strip_inline_code(line);
        let mut count = 0usize;
        for caps in md_link_re.captures_iter(&cleaned) {
            let lbl = caps.get(1).map(|m| m.as_str().trim().to_string());
            let url = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let kind = if url.to_ascii_lowercase().starts_with("file://") {
                "file"
            } else {
                "web"
            };
            count = push(kind, url, lbl, line_no, false);
        }
        for caps in bare_url_re.captures_iter(&cleaned) {
            let url = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let kind = if url.to_ascii_lowercase().starts_with("file://") {
                "file"
            } else {
                "web"
            };
            count = push(kind, url, None, line_no, false);
        }
        for caps in code_ref_re.captures_iter(line) {
            let cref = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if looks_like_code_ref(cref) {
                count = push("code", cref, None, line_no, false);
            }
        }
        if count >= 100 {
            break;
        }
    }
    out
}

fn looks_like_binary_asset(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".pdf", ".mp4", ".mp3", ".wav"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn is_remote_image_url(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("//")
        || lower.starts_with("file:")
        || lower.starts_with("blob:")
}

fn clean_local_media_target(raw: &str, all_media: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_remote_image_url(trimmed) {
        return None;
    }
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed).trim();
    let no_query = no_frag.split('?').next().unwrap_or(no_frag).trim();
    if no_query.is_empty() || is_remote_image_url(no_query) {
        return None;
    }
    let ok = if all_media {
        crate::vault::is_supported_media_ext(no_query)
    } else {
        crate::vault::is_supported_image_ext(no_query)
    };
    if ok {
        Some(no_query.to_string())
    } else {
        None
    }
}

/// Extract deduplicated local image/whiteboard asset paths embedded in Markdown (`![alt](path)` and `![[path]]`),
/// skipping fenced code blocks, inline code spans, and remote/data URLs.
pub fn parse_image_refs(body: &str) -> Vec<String> {
    parse_local_media_refs(body, false)
}

/// Extract deduplicated local media attachments (images, SVG, PDF, audio, video) embedded in Markdown.
pub fn parse_attachment_refs(body: &str) -> Vec<String> {
    parse_local_media_refs(body, true)
}

fn parse_local_media_refs(body: &str, all_media: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |cand: Option<String>| {
        if let Some(p) = cand {
            if !out.iter().any(|x| x == &p) {
                out.push(p);
            }
        }
    };
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                continue;
            }
        }
        if in_fence {
            continue;
        }
        let cleaned = strip_inline_code(line);
        let bytes = cleaned.as_bytes();
        let mut i = 0;
        while i + 2 < bytes.len() {
            if bytes[i] == b'!' && bytes[i + 1] == b'[' {
                // Obsidian wiki embed: ![[target.png|alias]]
                if i + 4 < bytes.len() && bytes[i + 2] == b'[' {
                    if let Some(rel_end) = cleaned[i + 3..].find("]]") {
                        let inner = &cleaned[i + 3..i + 3 + rel_end];
                        if !inner.contains('[') && !inner.contains('\n') {
                            let target = inner.split('|').next().unwrap_or(inner).trim();
                            push_unique(clean_local_media_target(target, all_media));
                        }
                        i = i + 3 + rel_end + 2;
                        continue;
                    }
                }
                // Standard Markdown image: ![alt](target "optional title")
                let mut j = i + 2;
                let mut found_close = None;
                while j < bytes.len() {
                    if bytes[j] == b'\\' && j + 1 < bytes.len() {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == b']' {
                        found_close = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(close_bracket) = found_close {
                    if close_bracket + 1 < bytes.len() && bytes[close_bracket + 1] == b'(' {
                        let start_url = close_bracket + 2;
                        let rest = &cleaned[start_url..];
                        let leading_ws = rest.len() - rest.trim_start().len();
                        let after_ws = &rest[leading_ws..];
                        if let Some(angle_rest) = after_ws.strip_prefix('<') {
                            if let Some(gt) = angle_rest.find('>') {
                                let target = &angle_rest[..gt];
                                push_unique(clean_local_media_target(target, all_media));
                                if let Some(rp) = angle_rest[gt + 1..].find(')') {
                                    i = start_url + leading_ws + 1 + gt + 1 + rp + 1;
                                    continue;
                                }
                            }
                        } else {
                            // Read until unescaped matching `)` while supporting optional title after whitespace
                            let rbytes = after_ws.as_bytes();
                            let mut k = 0;
                            let mut depth = 0usize;
                            let mut end_paren = None;
                            while k < rbytes.len() {
                                if rbytes[k] == b'\\' && k + 1 < rbytes.len() {
                                    k += 2;
                                    continue;
                                }
                                if rbytes[k] == b'(' {
                                    depth += 1;
                                } else if rbytes[k] == b')' {
                                    if depth == 0 {
                                        end_paren = Some(k);
                                        break;
                                    }
                                    depth -= 1;
                                }
                                k += 1;
                            }
                            if let Some(ep) = end_paren {
                                let inside = after_ws[..ep].trim();
                                // Strip trailing optional `"title"` or `'title'`
                                let target = if let Some(sp) = inside.find(|c: char| c.is_whitespace()) {
                                    let tail = inside[sp..].trim_start();
                                    if tail.starts_with('"') || tail.starts_with('\'') || tail.starts_with('(') {
                                        &inside[..sp]
                                    } else {
                                        inside
                                    }
                                } else {
                                    inside
                                };
                                push_unique(clean_local_media_target(target, all_media));
                                i = start_url + leading_ws + ep + 1;
                                continue;
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }
    out
}

fn strip_inline_code(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            let mut n = 0;
            while i + n < chars.len() && chars[i + n] == '`' {
                n += 1;
            }
            let mut j = i + n;
            let mut found = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let mut m = 0;
                    while j + m < chars.len() && chars[j + m] == '`' {
                        m += 1;
                    }
                    if m == n {
                        found = Some(j + m);
                        break;
                    }
                    j += m;
                    continue;
                }
                j += 1;
            }
            if let Some(end) = found {
                for _ in i..end {
                    out.push(' ');
                }
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Extract inline `#tag` tokens outside fenced/inline code blocks and URLs.
pub fn parse_inline_tags(body: &str) -> Vec<String> {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let re = TAG_RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s,;(\u{ff08}\[])#([\p{L}\p{N}_/-]{1,48})").unwrap()
    });
    let mut tags = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                continue;
            }
        }
        if in_fence {
            continue;
        }
        let cleaned = strip_inline_code(line);
        for caps in re.captures_iter(&cleaned) {
            let t = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if t.is_empty() || t.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            // Skip hex color codes like #fff, #111827, #2563eb
            if (t.len() == 3 || t.len() == 6 || t.len() == 8) && t.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            if !tags.iter().any(|x: &String| x == t) {
                tags.push(t.to_string());
            }
        }
    }
    tags
}

/// Rewrite intra-vault `[[old]]` / `![[old]]` wikilinks in both Markdown body and YAML frontmatter
/// (skipping `aliases`, `alias`, `title`, code fences, and inline code spans).
/// Preserves `#heading`, `#^block-id`, `|alias`, leading `!`, and YAML quoting.
pub fn rewrite_wikilinks(raw: &str, old_rel_path: &str, new_rel_path: &str) -> Option<String> {
    rewrite_wikilinks_inner(raw, old_rel_path, new_rel_path)
}

/// Rewrite intra-vault wikilinks (`[[...]]`, `![[...]]`, YAML frontmatter property wikilinks)
/// AND standard Markdown note links (`[label](relative/or/root/path.md#anchor)`).
pub fn rewrite_all_links(
    raw: &str,
    source_rel_path: &str,
    old_rel_path: &str,
    new_rel_path: &str,
) -> Option<String> {
    rewrite_all_links_for_move(raw, source_rel_path, source_rel_path, old_rel_path, new_rel_path)
}

/// Rewrite wikilinks, quoted YAML wikilinks, and standard Markdown relative note links when the source file itself
/// may also have moved (`orig_source_rel_path` -> `dest_source_rel_path`, e.g., during folder renames).
pub fn rewrite_all_links_for_move(
    raw: &str,
    orig_source_rel_path: &str,
    dest_source_rel_path: &str,
    old_rel_path: &str,
    new_rel_path: &str,
) -> Option<String> {
    let after_wiki = rewrite_wikilinks_inner(raw, old_rel_path, new_rel_path);
    let cur = after_wiki.as_deref().unwrap_or(raw);
    let after_md = rewrite_markdown_note_links(
        cur,
        orig_source_rel_path,
        dest_source_rel_path,
        old_rel_path,
        new_rel_path,
    );
    match (after_wiki, after_md) {
        (_, Some(final_s)) => Some(final_s),
        (Some(wiki_s), None) => Some(wiki_s),
        (None, None) => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DocExtKind {
    Md,
    Ipynb,
    Html,
    Canvas,
}

fn explicit_doc_ext(p: &str) -> Option<(DocExtKind, &str)> {
    let lower = p.to_ascii_lowercase();
    if lower.ends_with(".md") {
        Some((DocExtKind::Md, &p[p.len() - 3..]))
    } else if lower.ends_with(".ipynb") {
        Some((DocExtKind::Ipynb, &p[p.len() - 6..]))
    } else if lower.ends_with(".html") {
        Some((DocExtKind::Html, &p[p.len() - 5..]))
    } else if lower.ends_with(".htm") {
        Some((DocExtKind::Html, &p[p.len() - 4..]))
    } else if lower.ends_with(".canvas") {
        Some((DocExtKind::Canvas, &p[p.len() - 7..]))
    } else {
        None
    }
}

fn rewrite_wikilinks_in_text_span(
    text: &str,
    old_rel_path: &str,
    new_rel_path: &str,
) -> Option<String> {
    let old_stem = crate::vault::strip_note_ext(old_rel_path);
    let new_stem = crate::vault::strip_note_ext(new_rel_path);
    let old_base = old_stem.rsplit('/').next().unwrap_or(old_stem);
    let new_base = new_stem.rsplit('/').next().unwrap_or(new_stem);
    let old_ext = explicit_doc_ext(old_rel_path);
    let new_ext = explicit_doc_ext(new_rel_path);
    if old_stem == new_stem && old_ext.map(|(k, _)| k) == new_ext.map(|(k, _)| k) {
        return None;
    }

    let mut changed = false;
    let mut rebuilt = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 3 < bytes.len() && bytes[i] == b'[' && bytes[i + 1] == b'[' {
            if let Some(rel_end) = text[i + 2..].find("]]") {
                let inner = &text[i + 2..i + 2 + rel_end];
                let (left, alias_part) = match inner.split_once('|') {
                    Some((a, b)) => (a, Some(b)),
                    None => (inner, None),
                };
                let (target, head_part) = match left.split_once('#') {
                    Some((a, b)) => (a.trim(), Some(b)),
                    None => (left.trim(), None),
                };
                let target_ext = explicit_doc_ext(target);
                let ext_compatible = match (target_ext, old_ext) {
                    (Some((tk, _)), Some((ok, _))) => tk == ok,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                let target_clean = crate::vault::strip_note_ext(target);
                let replacement = if !ext_compatible {
                    None
                } else if target_clean.eq_ignore_ascii_case(old_stem) {
                    Some(new_stem)
                } else if target_clean.eq_ignore_ascii_case(old_base) && !target_clean.contains('/') {
                    Some(new_base)
                } else {
                    None
                };
                let preserved_ext = target_ext.map(|(_, orig_ext)| {
                    new_ext.map(|(_, ne)| ne).unwrap_or(orig_ext)
                });
                if let Some(rep) = replacement.filter(|r| {
                    let new_full_target = match preserved_ext {
                        Some(ext) => format!("{r}{ext}"),
                        None => (*r).to_string(),
                    };
                    new_full_target != target
                }) {
                    changed = true;
                    rebuilt.push_str("[[");
                    rebuilt.push_str(rep);
                    if let Some(ext) = preserved_ext {
                        rebuilt.push_str(ext);
                    }
                    if let Some(h) = head_part {
                        rebuilt.push('#');
                        rebuilt.push_str(h);
                    }
                    if let Some(al) = alias_part {
                        rebuilt.push('|');
                        rebuilt.push_str(al);
                    }
                    rebuilt.push_str("]]");
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        rebuilt.push(ch);
        i += ch.len_utf8();
    }
    if changed { Some(rebuilt) } else { None }
}

fn rewrite_wikilinks_inner(raw: &str, old_rel_path: &str, new_rel_path: &str) -> Option<String> {
    let old_stem = crate::vault::strip_note_ext(old_rel_path);
    let new_stem = crate::vault::strip_note_ext(new_rel_path);
    let old_base = old_stem.rsplit('/').next().unwrap_or(old_stem);
    let new_base = new_stem.rsplit('/').next().unwrap_or(new_stem);
    let old_ext = explicit_doc_ext(old_rel_path);
    let new_ext = explicit_doc_ext(new_rel_path);
    if old_stem == new_stem && old_ext.map(|(k, _)| k) == new_ext.map(|(k, _)| k) {
        return None;
    }

    // 1. Structurally rewrite YAML frontmatter string/array values (strictly skipping `aliases`, `alias`, `title`)
    let mut working_raw = raw.to_string();
    let mut fm_changed = false;
    if let (Some(yaml_block), _, _, _) = split_frontmatter(&working_raw) {
        let parsed = parse_yaml_map(yaml_block);
        let mut patch = Map::new();
        for (k, v) in &parsed {
            if matches!(k.to_ascii_lowercase().as_str(), "aliases" | "alias" | "title") {
                continue;
            }
            match v {
                Value::String(s) => {
                    if let Some(rewritten) = rewrite_wikilinks_in_text_span(s, old_rel_path, new_rel_path) {
                        patch.insert(k.clone(), Value::String(rewritten));
                    }
                }
                Value::Array(items) => {
                    let mut arr_changed = false;
                    let mut next_items = Vec::with_capacity(items.len());
                    for it in items {
                        if let Value::String(s) = it {
                            if let Some(rewritten) = rewrite_wikilinks_in_text_span(s, old_rel_path, new_rel_path) {
                                arr_changed = true;
                                next_items.push(Value::String(rewritten));
                                continue;
                            }
                        }
                        next_items.push(it.clone());
                    }
                    if arr_changed {
                        patch.insert(k.clone(), Value::Array(next_items));
                    }
                }
                _ => {}
            }
        }
        if !patch.is_empty() {
            working_raw = apply_properties(&working_raw, &patch, false);
            fm_changed = true;
        }
    }

    let (_, _, fm_lines, eol) = split_frontmatter(&working_raw);
    let has_trailing = working_raw.ends_with('\n');
    let mut body_changed = false;
    let mut out_lines = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for (line_idx, line) in working_raw.lines().enumerate() {
        let l = line.trim_end_matches('\r');
        // Frontmatter was already handled structurally above
        if line_idx < fm_lines {
            out_lines.push(l.to_string());
            continue;
        }
        let trimmed = l.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                out_lines.push(l.to_string());
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                out_lines.push(l.to_string());
                continue;
            }
        }
        if in_fence {
            out_lines.push(l.to_string());
            continue;
        }

        let mut rebuilt = String::with_capacity(l.len());
        let bytes = l.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // Preserve multi-backtick inline code spans verbatim
            if bytes[i] == b'`' {
                let mut n = 0;
                while i + n < bytes.len() && bytes[i + n] == b'`' {
                    n += 1;
                }
                let mut j = i + n;
                let mut found_end = None;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let mut m = 0;
                        while j + m < bytes.len() && bytes[j + m] == b'`' {
                            m += 1;
                        }
                        if m == n {
                            found_end = Some(j + m);
                            break;
                        }
                        j += m;
                        continue;
                    }
                    j += 1;
                }
                if let Some(end) = found_end {
                    rebuilt.push_str(&l[i..end]);
                    i = end;
                    continue;
                }
                rebuilt.push_str(&l[i..i + n]);
                i += n;
                continue;
            }
            if i + 3 < bytes.len() && bytes[i] == b'[' && bytes[i + 1] == b'[' {
                if let Some(rel_end) = l[i + 2..].find("]]") {
                    let inner = &l[i + 2..i + 2 + rel_end];
                    let (left, alias_part) = match inner.split_once('|') {
                        Some((a, b)) => (a, Some(b)),
                        None => (inner, None),
                    };
                    let (target, head_part) = match left.split_once('#') {
                        Some((a, b)) => (a.trim(), Some(b)),
                        None => (left.trim(), None),
                    };
                    let target_ext = explicit_doc_ext(target);
                    let ext_compatible = match (target_ext, old_ext) {
                        (Some((tk, _)), Some((ok, _))) => tk == ok,
                        (Some(_), None) => false,
                        (None, _) => true,
                    };
                    let target_clean = crate::vault::strip_note_ext(target);
                    let replacement = if !ext_compatible {
                        None
                    } else if target_clean.eq_ignore_ascii_case(old_stem) {
                        Some(new_stem)
                    } else if target_clean.eq_ignore_ascii_case(old_base) && !target_clean.contains('/') {
                        Some(new_base)
                    } else {
                        None
                    };
                    let preserved_ext = target_ext.map(|(_, orig_ext)| {
                        new_ext.map(|(_, ne)| ne).unwrap_or(orig_ext)
                    });
                    if let Some(rep) = replacement.filter(|r| {
                        let new_full_target = match preserved_ext {
                            Some(ext) => format!("{r}{ext}"),
                            None => (*r).to_string(),
                        };
                        new_full_target != target
                    }) {
                        body_changed = true;
                        rebuilt.push_str("[[");
                        rebuilt.push_str(rep);
                        if let Some(ext) = preserved_ext {
                            rebuilt.push_str(ext);
                        }
                        if let Some(h) = head_part {
                            rebuilt.push('#');
                            rebuilt.push_str(h);
                        }
                        if let Some(al) = alias_part {
                            rebuilt.push('|');
                            rebuilt.push_str(al);
                        }
                        rebuilt.push_str("]]");
                        i = i + 2 + rel_end + 2;
                        continue;
                    }
                }
            }
            let ch = l[i..].chars().next().unwrap();
            rebuilt.push(ch);
            i += ch.len_utf8();
        }
        out_lines.push(rebuilt);
    }

    if !body_changed && !fm_changed {
        return None;
    }
    if !body_changed {
        return Some(working_raw);
    }
    let mut out = out_lines.join(eol);
    if has_trailing {
        out.push_str(eol);
    }
    Some(out)
}

fn resolve_md_href_from_note(source_rel_path: &str, href_path: &str) -> Option<String> {
    let decoded = href_path.trim().replace("%20", " ").replace('\\', "/");
    if decoded.is_empty()
        || decoded.starts_with("http://")
        || decoded.starts_with("https://")
        || decoded.starts_with("mailto:")
        || decoded.starts_with("file:")
        || decoded.starts_with("yi-note:")
        || decoded.starts_with('#')
    {
        return None;
    }
    if let Some(stripped) = decoded.strip_prefix('/') {
        return crate::vault::normalize_rel_path(stripped).ok();
    }
    let mut stack: Vec<&str> = Vec::new();
    if let Some((dir, _)) = source_rel_path.rsplit_once('/') {
        for seg in dir.split('/') {
            if !seg.is_empty() && seg != "." {
                stack.push(seg);
            }
        }
    }
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop()?;
        } else {
            stack.push(seg);
        }
    }
    if stack.is_empty() {
        return None;
    }
    crate::vault::normalize_rel_path(&stack.join("/")).ok()
}

fn relative_path_between(from_note: &str, to_note: &str) -> String {
    let from_dirs: Vec<&str> = from_note
        .rsplit_once('/')
        .map(|(d, _)| d.split('/').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let to_parts: Vec<&str> = to_note.split('/').filter(|s| !s.is_empty()).collect();
    let mut common = 0;
    while common < from_dirs.len() && common + 1 < to_parts.len() && from_dirs[common] == to_parts[common] {
        common += 1;
    }
    let mut rel_parts: Vec<String> = Vec::new();
    for _ in common..from_dirs.len() {
        rel_parts.push("..".into());
    }
    for p in &to_parts[common..] {
        rel_parts.push((*p).to_string());
    }
    rel_parts.join("/")
}

/// Rewrite standard Markdown note links `[label](relative/path.md#anchor)` outside YAML, code fences, and inline code.
fn rewrite_markdown_note_links(
    raw: &str,
    orig_source_rel_path: &str,
    dest_source_rel_path: &str,
    old_rel_path: &str,
    new_rel_path: &str,
) -> Option<String> {
    if old_rel_path == new_rel_path && orig_source_rel_path == dest_source_rel_path {
        return None;
    }
    let (_, _, fm_lines, eol) = split_frontmatter(raw);
    let has_trailing = raw.ends_with('\n');
    let mut changed = false;
    let mut out_lines = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for (line_idx, line) in raw.lines().enumerate() {
        let l = line.trim_end_matches('\r');
        if line_idx < fm_lines {
            out_lines.push(l.to_string());
            continue;
        }
        let trimmed = l.trim_start();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                out_lines.push(l.to_string());
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                out_lines.push(l.to_string());
                continue;
            }
        }
        if in_fence {
            out_lines.push(l.to_string());
            continue;
        }

        let mut rebuilt = String::with_capacity(l.len());
        let bytes = l.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let mut n = 0;
                while i + n < bytes.len() && bytes[i + n] == b'`' {
                    n += 1;
                }
                let mut j = i + n;
                let mut found_end = None;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let mut m = 0;
                        while j + m < bytes.len() && bytes[j + m] == b'`' {
                            m += 1;
                        }
                        if m == n {
                            found_end = Some(j + m);
                            break;
                        }
                        j += m;
                        continue;
                    }
                    j += 1;
                }
                if let Some(end) = found_end {
                    rebuilt.push_str(&l[i..end]);
                    i = end;
                    continue;
                }
                rebuilt.push_str(&l[i..i + n]);
                i += n;
                continue;
            }

            // Standard link `[label](dest)` (skip `![alt](img)` and `[[wikilink]]`)
            let is_img = i > 0 && bytes[i - 1] == b'!';
            if bytes[i] == b'[' && !is_img && !(i + 1 < bytes.len() && bytes[i + 1] == b'[') {
                if let Some(rel_cb) = l[i + 1..].find(']') {
                    let cb = i + 1 + rel_cb;
                    if cb + 1 < bytes.len() && bytes[cb + 1] == b'(' {
                        if let Some(rel_cp) = l[cb + 2..].find(')') {
                            let cp = cb + 2 + rel_cp;
                            let dest_raw = l[cb + 2..cp].trim();
                            let (angle_wrapped, inner_dest) = if dest_raw.starts_with('<') && dest_raw.ends_with('>') {
                                (true, &dest_raw[1..dest_raw.len() - 1])
                            } else {
                                (false, dest_raw)
                            };
                            let (href_path, frag_part) = match inner_dest.split_once('#') {
                                Some((p, f)) => (p, Some(f)),
                                None => (inner_dest, None),
                            };
                            let matched_direct = href_path
                                .replace("%20", " ")
                                .replace('\\', "/")
                                .eq_ignore_ascii_case(old_rel_path);
                            let resolved = resolve_md_href_from_note(orig_source_rel_path, href_path);
                            let matched_rel = resolved
                                .as_deref()
                                .is_some_and(|r| r.eq_ignore_ascii_case(old_rel_path));
                            if matched_direct || matched_rel {
                                let next_path = if href_path.starts_with("./") || href_path.starts_with("../") || !matched_direct {
                                    let rel = relative_path_between(dest_source_rel_path, new_rel_path);
                                    if href_path.starts_with("./") && !rel.starts_with("../") {
                                        format!("./{rel}")
                                    } else {
                                        rel
                                    }
                                } else {
                                    new_rel_path.to_string()
                                };
                                let encoded_path = if !angle_wrapped && next_path.contains(' ') {
                                    next_path.replace(' ', "%20")
                                } else {
                                    next_path
                                };
                                let mut full_dest = encoded_path;
                                if let Some(f) = frag_part {
                                    full_dest.push('#');
                                    full_dest.push_str(f);
                                }
                                let final_dest = if angle_wrapped {
                                    format!("<{full_dest}>")
                                } else {
                                    full_dest
                                };
                                if final_dest != dest_raw {
                                    changed = true;
                                    rebuilt.push_str(&l[i..cb + 2]);
                                    rebuilt.push_str(&final_dest);
                                    rebuilt.push(')');
                                    i = cp + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            let ch = l[i..].chars().next().unwrap();
            rebuilt.push(ch);
            i += ch.len_utf8();
        }
        out_lines.push(rebuilt);
    }

    if !changed {
        return None;
    }
    let mut out = out_lines.join(eol);
    if has_trailing {
        out.push_str(eol);
    }
    Some(out)
}

/// Produce a clean single-paragraph excerpt from Markdown body text.
pub fn make_excerpt(body: &str, max_chars: usize) -> String {
    let mut parts = Vec::new();
    let mut in_fence = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || t.is_empty() || t == "---" || t == "***" {
            continue;
        }
        // Strip leading markdown markers
        let s = t
            .trim_start_matches('#')
            .trim_start_matches('>')
            .trim_start()
            .trim_start_matches("- [x] ")
            .trim_start_matches("- [X] ")
            .trim_start_matches("- [ ] ")
            .trim_start_matches("- ")
            .trim_start_matches("* ")
            .trim();
        if s.is_empty() || s.starts_with("![") {
            continue;
        }
        parts.push(s.replace("**", "").replace("[[", "").replace("]]", ""));
        if parts.iter().map(|p| p.chars().count()).sum::<usize>() >= max_chars {
            break;
        }
    }
    let joined = parts.join(" ");
    let mut out: String = joined.chars().take(max_chars).collect();
    if joined.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Detect secrets/credentials in AI-written note content (matches `yi_memory` rules).
pub fn detect_secret(text: &str) -> Option<&'static str> {
    static RULES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        vec![
            ("Private key content", Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap()),
            ("OpenAI / Anthropic API Key", Regex::new(r"\bsk-(?:ant|proj|live|test)-[A-Za-z0-9_-]{16,}").unwrap()),
            ("API Key", Regex::new(r"\bsk-[A-Za-z0-9]{32,}\b").unwrap()),
            ("GitHub Token", Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b").unwrap()),
            ("GitHub PAT", Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b").unwrap()),
            ("AWS Access Key", Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap()),
            ("Slack Token", Regex::new(r"\bxox[baprs]-[0-9A-Za-z-]{16,}\b").unwrap()),
            ("JWT Token", Regex::new(r"\beyJ[A-Za-z0-9_-]{16,}\.eyJ[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\b").unwrap()),
            (
                "Plaintext password or secret assignment",
                Regex::new(r#"(?i)\b(?:password|passwd|api[_-]?key|secret[_-]?key|access[_-]?token|auth[_-]?token)[ \t]*[:=][ \t]*["']?([^\s"']{8,})["']?"#).unwrap(),
            ),
        ]
    });
    let is_env_var_ref = |val: &str| -> bool {
        if let Some(inner) = val.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
            return !inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        }
        if let Some(rest) = val.strip_prefix('$') {
            return !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && rest.chars().any(|c| c.is_ascii_uppercase());
        }
        false
    };
    for (label, re) in rules {
        for caps in re.captures_iter(text) {
            if let Some(val) = caps.get(1).map(|m| m.as_str()) {
                let lower = val.to_ascii_lowercase();
                if val.chars().all(|c| c == '*' || c == 'x' || c == 'X' || c == '.')
                    || lower.starts_with("your_")
                    || lower.starts_with("your-")
                    || lower.starts_with("example")
                    || lower.starts_with("changeme")
                    || lower.starts_with("placeholder")
                    || lower.starts_with('<')
                    || is_env_var_ref(val)
                {
                    continue;
                }
            }
            return Some(label);
        }
    }
    None
}
