//! Obsidian-compatible transclusion (`![[Note]]`, `![[Note#Heading]]`, `![[Note#^block-id]]`)
//! and embedded media resolver with bounded byte truncation, cycle detection, and MCP expansion.

use crate::markdown::{extract_trailing_block_id, make_etag, parse_blocks, parse_doc, prop_string};
use crate::types::{EmbedResolveResult, NoteBlock, VaultConfig};
use crate::vault::{
    is_supported_media_ext, nfc_lower, resolve_existing_media_asset, resolve_in_vault,
    strip_note_ext, VaultIndex, MAX_NOTE_BYTES,
};
use std::collections::HashSet;
use std::path::Path;

/// Soft byte cap for a single embedded Markdown transclusion payload (32 KiB).
pub const MAX_EMBED_BYTES: usize = 32 * 1024;
/// Maximum nested transclusion depth for UI / MCP expansion.
pub const MAX_EMBED_DEPTH: usize = 3;
/// Cumulative byte budget across all expanded embeds in a single MCP `get(expandEmbeds=true)` call (128 KiB).
const MAX_EXPAND_TOTAL_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone)]
pub struct ParsedEmbedTarget {
    pub page_target: String,
    pub heading: Option<String>,
    pub block_id: Option<String>,
    pub raw_fragment: Option<String>,
}

/// Split `Target#Heading`, `Target#^block-id`, `doc.pdf#page=2`, or `#^block-id` cleanly.
/// Any trailing `|alias` or `|size` suffix should already be stripped before calling,
/// though we defensively strip `|...` here as well.
pub fn parse_embed_target(raw: &str) -> ParsedEmbedTarget {
    let base = raw.split('|').next().unwrap_or(raw).trim();
    match base.split_once('#') {
        Some((left, right)) => {
            let page_target = left.trim().to_string();
            let frag = right.trim();
            if frag.is_empty() {
                return ParsedEmbedTarget {
                    page_target,
                    heading: None,
                    block_id: None,
                    raw_fragment: None,
                };
            }
            if let Some(bid) = frag.strip_prefix('^') {
                let clean = bid.trim();
                ParsedEmbedTarget {
                    page_target,
                    heading: None,
                    block_id: (!clean.is_empty()).then(|| clean.to_string()),
                    raw_fragment: Some(frag.to_string()),
                }
            } else {
                ParsedEmbedTarget {
                    page_target,
                    heading: Some(frag.to_string()),
                    block_id: None,
                    raw_fragment: Some(frag.to_string()),
                }
            }
        }
        None => ParsedEmbedTarget {
            page_target: base.to_string(),
            heading: None,
            block_id: None,
            raw_fragment: None,
        },
    }
}

fn norm_heading(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn slug_heading(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in s.trim().to_lowercase().chars() {
        if c.is_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if (c.is_whitespace() || c == '-') && !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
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

fn parse_atx_heading(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let mut text = rest.trim();
    // Strip optional closing `###`
    let stripped = text.trim_end_matches('#').trim_end();
    if text.ends_with('#') && stripped.len() < text.len() && text.as_bytes().get(stripped.len()) == Some(&b' ') {
        text = stripped;
    }
    // Strip trailing `^block-id` when matching heading names
    if let Some((head, _)) = extract_trailing_block_id(text) {
        text = head.trim();
    }
    Some((hashes as u8, text.to_string()))
}

/// Extract a heading section from `body`: starts at the matched heading line and ends immediately
/// before the next heading whose level is `<= matched_level` (ignoring fenced code blocks).
pub fn extract_heading_section(
    body: &str,
    frontmatter_lines: usize,
    heading: &str,
) -> Option<(String, usize, usize)> {
    let wanted = norm_heading(heading);
    let wanted_slug = slug_heading(heading);
    if wanted.is_empty() {
        return None;
    }

    let lines: Vec<&str> = body.lines().collect();
    let mut headings: Vec<(usize, u8, String)> = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for (idx, line) in lines.iter().enumerate() {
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
        if let Some((level, text)) = parse_atx_heading(line) {
            headings.push((idx, level, text));
        }
    }

    let matched_pos = headings
        .iter()
        .position(|(_, _, t)| norm_heading(t) == wanted)
        .or_else(|| {
            (!wanted_slug.is_empty())
                .then(|| headings.iter().position(|(_, _, t)| slug_heading(t) == wanted_slug))
                .flatten()
        })
        .or_else(|| headings.iter().position(|(_, _, t)| norm_heading(t).contains(&wanted)))?;

    let (start_idx, matched_level, _) = headings[matched_pos];
    let end_exclusive = headings
        .iter()
        .skip(matched_pos + 1)
        .find(|(_, lvl, _)| *lvl <= matched_level)
        .map(|(idx, _, _)| *idx)
        .unwrap_or(lines.len());

    let mut end_idx = end_exclusive;
    while end_idx > start_idx + 1 && lines[end_idx - 1].trim().is_empty() {
        end_idx -= 1;
    }

    let slice = lines[start_idx..end_idx].join("\n");
    let start_line = frontmatter_lines + start_idx + 1;
    let end_line = frontmatter_lines + end_idx;
    Some((slice, start_line, end_line))
}

/// Extract the exact block lines addressed by `^block_id`, stripping the trailing `^block-id` token cleanly.
pub fn extract_block_slice(
    body: &str,
    frontmatter_lines: usize,
    blocks: &[NoteBlock],
    block_id: &str,
) -> Option<(String, usize, usize)> {
    let bid_low = block_id.trim().to_ascii_lowercase();
    let blk = blocks.iter().find(|b| b.id.eq_ignore_ascii_case(&bid_low))?;
    let lines: Vec<&str> = body.lines().collect();
    let start_idx = blk.start_line.saturating_sub(frontmatter_lines + 1);
    let end_idx = blk
        .end_line
        .saturating_sub(frontmatter_lines)
        .min(lines.len());
    if start_idx >= end_idx || start_idx >= lines.len() {
        return None;
    }
    let mut out_lines: Vec<String> = lines[start_idx..end_idx]
        .iter()
        .map(|l| (*l).to_string())
        .collect();
    if let Some(last) = out_lines.last_mut() {
        if let Some((head, _)) = extract_trailing_block_id(last) {
            *last = head.to_string();
        }
    }
    while out_lines.len() > 1 && out_lines.last().is_some_and(|l| l.trim().is_empty()) {
        out_lines.pop();
    }
    Some((out_lines.join("\n"), blk.start_line, blk.end_line))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut cut = max_bytes.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    // Prefer snapping back to a line boundary when close
    if let Some(nl) = s[..cut].rfind('\n') {
        if nl > cut / 2 {
            cut = nl;
        }
    }
    (s[..cut].to_string(), true)
}

/// Resolve a single `![[target]]` embed (Markdown transclusion or local media asset).
pub fn resolve_embed(
    vault: &VaultConfig,
    idx: &VaultIndex,
    source_path: Option<&str>,
    raw_target: &str,
    ancestors: &[String],
    max_bytes: usize,
) -> EmbedResolveResult {
    let parsed = parse_embed_target(raw_target);
    let anchor = parsed.raw_fragment.clone();

    // 1. Check media asset (image / pdf / audio / video) when page_target has a media extension
    if !parsed.page_target.is_empty() && is_supported_media_ext(&parsed.page_target) {
        if let Ok((canonical_rel, _, size_bytes, mime_type, preview_kind, etag)) =
            resolve_existing_media_asset(vault, source_path, &parsed.page_target)
        {
            let title = canonical_rel
                .rsplit('/')
                .next()
                .unwrap_or(&canonical_rel)
                .to_string();
            return EmbedResolveResult {
                kind: preview_kind.to_string(),
                target: raw_target.to_string(),
                resolved_path: Some(canonical_rel),
                title: Some(title),
                markdown: None,
                start_line: None,
                end_line: None,
                truncated: false,
                mime_type: Some(mime_type),
                size_bytes: Some(size_bytes),
                etag: Some(etag),
                anchor,
            };
        }
        return EmbedResolveResult {
            kind: "missing".into(),
            target: raw_target.to_string(),
            resolved_path: None,
            title: None,
            markdown: None,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: None,
            size_bytes: None,
            etag: None,
            anchor,
        };
    }

    // 2. Resolve Markdown note path (same-page anchor when page_target is empty)
    let resolved_path = if parsed.page_target.is_empty() {
        source_path.map(str::to_string)
    } else {
        idx.resolve_wikilink(&parsed.page_target)
    };
    let Some(rel_path) = resolved_path else {
        return EmbedResolveResult {
            kind: "missing".into(),
            target: raw_target.to_string(),
            resolved_path: None,
            title: None,
            markdown: None,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: None,
            size_bytes: None,
            etag: None,
            anchor,
        };
    };

    // 3. Cycle guard: check normalized (path, anchor) or whole-note path in ancestors
    let rel_low = nfc_lower(&rel_path);
    let self_anchor_key = parsed
        .raw_fragment
        .as_deref()
        .map(|f| format!("{rel_low}#{}", nfc_lower(f)));
    let is_cycle = ancestors.iter().any(|a| {
        let a_low = nfc_lower(a);
        if let Some(ref sk) = self_anchor_key {
            if a_low == *sk {
                return true;
            }
        }
        if a_low == rel_low {
            // Allow same-page heading/block transclusion only when targeting a specific anchor not yet in `ancestors`
            if source_path.is_some_and(|sp| nfc_lower(sp) == rel_low) && self_anchor_key.is_some() {
                return false;
            }
            return true;
        }
        false
    });
    if is_cycle {
        let title = idx
            .notes
            .get(&rel_path)
            .map(|n| n.meta.title.clone())
            .unwrap_or_else(|| strip_note_ext(rel_path.rsplit('/').next().unwrap_or(&rel_path)).to_string());
        return EmbedResolveResult {
            kind: "cycle".into(),
            target: raw_target.to_string(),
            resolved_path: Some(rel_path),
            title: Some(title),
            markdown: None,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: None,
            size_bytes: None,
            etag: None,
            anchor,
        };
    }

    // Only Markdown files support transclusion rendering; canvases return a non-recursive summary card
    if crate::canvas::is_canvas_path(&rel_path) {
        let note = idx.notes.get(&rel_path);
        let title = note
            .map(|n| n.meta.title.clone())
            .unwrap_or_else(|| strip_note_ext(rel_path.rsplit('/').next().unwrap_or(&rel_path)).to_string());
        let summary = note
            .map(|n| n.meta.excerpt.clone())
            .filter(|s| !s.is_empty());
        return EmbedResolveResult {
            kind: "canvas".into(),
            target: raw_target.to_string(),
            resolved_path: Some(rel_path),
            title: Some(title),
            markdown: summary,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: Some("application/json".into()),
            size_bytes: note.map(|n| n.meta.size_bytes),
            etag: note.map(|n| n.meta.etag.clone()),
            anchor,
        };
    }

    let is_md = rel_path.to_ascii_lowercase().ends_with(".md");
    if !is_md {
        return EmbedResolveResult {
            kind: "missing".into(),
            target: raw_target.to_string(),
            resolved_path: Some(rel_path),
            title: None,
            markdown: None,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: None,
            size_bytes: None,
            etag: None,
            anchor,
        };
    }

    let Ok(full) = resolve_in_vault(Path::new(&vault.root_path), &rel_path, false) else {
        return EmbedResolveResult {
            kind: "missing".into(),
            target: raw_target.to_string(),
            resolved_path: Some(rel_path),
            title: None,
            markdown: None,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: None,
            size_bytes: None,
            etag: None,
            anchor,
        };
    };
    let file_meta = match std::fs::metadata(&full) {
        Ok(m) if m.is_file() && m.len() <= MAX_NOTE_BYTES as u64 => m,
        _ => {
            return EmbedResolveResult {
                kind: "missing".into(),
                target: raw_target.to_string(),
                resolved_path: Some(rel_path),
                title: None,
                markdown: None,
                start_line: None,
                end_line: None,
                truncated: false,
                mime_type: None,
                size_bytes: None,
                etag: None,
                anchor,
            };
        }
    };
    let Ok(raw) = std::fs::read_to_string(&full) else {
        return EmbedResolveResult {
            kind: "missing".into(),
            target: raw_target.to_string(),
            resolved_path: Some(rel_path),
            title: None,
            markdown: None,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: None,
            size_bytes: None,
            etag: None,
            anchor,
        };
    };

    let mtime_ms = file_meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let etag = make_etag(mtime_ms, raw.as_bytes());
    let doc = parse_doc(&raw);
    let title = idx
        .notes
        .get(&rel_path)
        .map(|n| n.meta.title.clone())
        .unwrap_or_else(|| {
            prop_string(&doc.properties, "title")
                .unwrap_or_else(|| strip_note_ext(rel_path.rsplit('/').next().unwrap_or(&rel_path)).to_string())
        });

    let slice_opt: Option<(String, usize, usize)> = if let Some(ref bid) = parsed.block_id {
        let blocks = parse_blocks(&doc.body, doc.frontmatter_lines);
        extract_block_slice(&doc.body, doc.frontmatter_lines, &blocks, bid)
    } else if let Some(ref hd) = parsed.heading {
        extract_heading_section(&doc.body, doc.frontmatter_lines, hd)
    } else {
        let line_count = doc.body.lines().count().max(1);
        Some((
            doc.body.clone(),
            doc.frontmatter_lines + 1,
            doc.frontmatter_lines + line_count,
        ))
    };

    let Some((slice, start_line, end_line)) = slice_opt else {
        return EmbedResolveResult {
            kind: "missing".into(),
            target: raw_target.to_string(),
            resolved_path: Some(rel_path),
            title: Some(title),
            markdown: None,
            start_line: None,
            end_line: None,
            truncated: false,
            mime_type: None,
            size_bytes: None,
            etag: Some(etag),
            anchor,
        };
    };

    let cap = max_bytes.clamp(1024, 128 * 1024);
    let (markdown, truncated) = truncate_utf8_bytes(&slice, cap);

    EmbedResolveResult {
        kind: "note".into(),
        target: raw_target.to_string(),
        resolved_path: Some(rel_path),
        title: Some(title),
        markdown: Some(markdown),
        start_line: Some(start_line),
        end_line: Some(end_line),
        truncated,
        mime_type: Some("text/markdown".into()),
        size_bytes: Some(slice.len() as u64),
        etag: Some(etag),
        anchor,
    }
}

/// Expand `![[Note]]` / `![[Note#Heading]]` / `![[Note#^block-id]]` transclusions in Markdown body
/// for AI consumers (`yi_notes` MCP `get` with `expandEmbeds: true`). Bounded by `max_depth`, cycle-guarded,
/// and capped by a cumulative byte budget (`MAX_EXPAND_TOTAL_BYTES`).
pub fn expand_embeds_in_markdown(
    vault: &VaultConfig,
    idx: &VaultIndex,
    source_path: &str,
    body: &str,
    max_depth: usize,
) -> String {
    let mut visited = HashSet::new();
    visited.insert(nfc_lower(source_path));
    let mut budget = MAX_EXPAND_TOTAL_BYTES;
    expand_embeds_rec(
        vault,
        idx,
        source_path,
        body,
        max_depth.min(MAX_EMBED_DEPTH),
        &mut visited,
        &mut budget,
    )
}

fn expand_embeds_rec(
    vault: &VaultConfig,
    idx: &VaultIndex,
    source_path: &str,
    body: &str,
    depth_left: usize,
    visited: &mut HashSet<String>,
    budget: &mut usize,
) -> String {
    if depth_left == 0 || *budget == 0 {
        return body.to_string();
    }
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((ch, n)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = n;
                out_lines.push(line.to_string());
                continue;
            } else if ch == fence_char && n >= fence_len && trimmed[n..].trim().is_empty() {
                in_fence = false;
                out_lines.push(line.to_string());
                continue;
            }
        }
        if !in_fence && *budget > 0 && trimmed.starts_with("![[") && trimmed.ends_with("]]") && trimmed.len() > 5 {
            let inner = &trimmed[3..trimmed.len() - 2];
            if !inner.contains('[') && !inner.contains("]]") {
                let parsed = parse_embed_target(inner);
                if !is_supported_media_ext(&parsed.page_target) {
                    let ancestors: Vec<String> = visited.iter().cloned().collect();
                    let cap = MAX_EMBED_BYTES.min(*budget);
                    let res = resolve_embed(vault, idx, Some(source_path), inner, &ancestors, cap);
                    if res.kind == "note" {
                        if let (Some(rp), Some(md)) = (res.resolved_path, res.markdown) {
                            *budget = budget.saturating_sub(md.len());
                            let rp_low = nfc_lower(&rp);
                            let inserted_path = visited.insert(rp_low.clone());
                            let anchor_key = res
                                .anchor
                                .as_deref()
                                .map(|a| format!("{rp_low}#{}", nfc_lower(a)));
                            let inserted_anchor = anchor_key
                                .as_ref()
                                .map(|k| visited.insert(k.clone()))
                                .unwrap_or(false);
                            let expanded = if depth_left > 1 && *budget > 0 {
                                expand_embeds_rec(vault, idx, &rp, &md, depth_left - 1, visited, budget)
                            } else {
                                md
                            };
                            if inserted_anchor {
                                if let Some(k) = anchor_key {
                                    visited.remove(&k);
                                }
                            }
                            if inserted_path {
                                visited.remove(&rp_low);
                            }
                            out_lines.push(format!("<!-- embed-start: {inner} ({rp}) -->"));
                            out_lines.push(expanded);
                            out_lines.push(format!("<!-- embed-end: {inner} -->"));
                            continue;
                        }
                    }
                }
            }
        }
        out_lines.push(line.to_string());
    }
    out_lines.join("\n")
}
