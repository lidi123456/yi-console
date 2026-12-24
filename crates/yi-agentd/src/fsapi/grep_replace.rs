use super::search_index::file_list;
use super::write_upload::write;
use super::{dir_not_found, mtime, strip_verbatim};
use anyhow::Result;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use yi_proto::{error_codes, AppError, ErrorDetail};

/// Options for [`grep`] / [`replace`]. include / exclude are comma-separated globs (VS Code's "files to include / exclude")
#[derive(Default)]
pub struct GrepOpts {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub include: String,
    pub exclude: String,
    /// Only these files (relative, /-separated): VS Code's "search only in open editors"
    pub paths: Option<Vec<String>>,
    /// Replacement text: grep then also returns what each match would become
    pub replace: Option<String>,
    pub preserve_case: bool,
    /// Optional unsaved draft overrides keyed by repo-relative /-separated path
    pub overrides: HashMap<String, String>,
}

/// Turn "a, b" into one regex over /-separated relative paths, following VS Code's search globs: `*` `?` stay
/// within a path segment, `**` crosses them, `{a,b}` alternates, `[..]` is a class. A pattern starting with `/` or `./`
/// is anchored at the root, anything else may match at any depth; a match on a folder also covers everything inside it
pub(crate) fn glob_set(list: &str) -> Result<Option<regex::Regex>> {
    let mut alts = vec![];
    for pat in split_globs(list) {
        let anchored = pat.starts_with('/') || pat.starts_with("./");
        let pat = pat.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
        if pat.is_empty() {
            continue;
        }
        let mut re = String::from(if anchored { "" } else { "(?:.*/)?" });
        let cs: Vec<char> = pat.chars().collect();
        let mut i = 0;
        let mut depth = 0;
        while i < cs.len() {
            match cs[i] {
                '*' if cs.get(i + 1) == Some(&'*') => {
                    i += 1;
                    if cs.get(i + 1) == Some(&'/') {
                        i += 1;
                        re.push_str("(?:.*/)?");
                    } else {
                        re.push_str(".*");
                    }
                }
                '*' => re.push_str("[^/]*"),
                '?' => re.push_str("[^/]"),
                '{' => {
                    depth += 1;
                    re.push_str("(?:");
                }
                '}' if depth > 0 => {
                    depth -= 1;
                    re.push(')');
                }
                ',' if depth > 0 => re.push('|'),
                '[' => match cs[i + 1..].iter().position(|&c| c == ']') {
                    Some(n) if n > 0 => {
                        let body: String = cs[i + 1..i + 1 + n].iter().collect();
                        let body = body.replacen('!', "^", usize::from(body.starts_with('!')));
                        re.push('[');
                        re.push_str(&body.replace('\\', "\\\\"));
                        re.push(']');
                        i += n + 1;
                    }
                    _ => re.push_str("\\["),
                },
                c => re.push_str(&regex::escape(&c.to_string())),
            }
            i += 1;
        }
        for _ in 0..depth {
            re.push(')');
        }
        alts.push(format!("(?:{re})"));
    }
    if alts.is_empty() {
        return Ok(None);
    }
    let src = format!("^(?:{})(?:/.*)?$", alts.join("|"));
    // Windows and default macOS APFS paths are case-insensitive, so match globs accordingly
    let re = regex::RegexBuilder::new(&src)
        .case_insensitive(cfg!(any(windows, target_os = "macos")))
        .build()
        .map_err(|e| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidGlob",
                format!("Invalid file pattern: {e}"),
            )
            .param("cause", e.to_string())
        })?;
    Ok(Some(re))
}

/// Split on commas that aren't inside {..}
fn split_globs(list: &str) -> Vec<&str> {
    let (mut out, mut depth, mut from) = (vec![], 0i32, 0);
    for (i, c) in list.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth <= 0 => {
                out.push(list[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(list[from..].trim());
    out.retain(|s| !s.is_empty());
    out
}

/// Compiled query shared by search and replace, so both see exactly the same matches
struct Matcher {
    re: regex::Regex,
    whole_word: bool,
    /// Replacement pattern (regex mode expands $1 etc.)
    replace: Option<Vec<Piece>>,
    preserve_case: bool,
}

impl Matcher {
    fn new(query: &str, o: &GrepOpts) -> Result<Self> {
        let src = if o.regex { query.to_string() } else { regex::escape(query) };
        let re = regex::RegexBuilder::new(&src)
            .case_insensitive(!o.case_sensitive)
            .size_limit(1 << 22)
            .build()
            .map_err(|e| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "fs.invalidRegex",
                    format!("Invalid regular expression: {e}"),
                )
                .param("cause", e.to_string())
            })?;
        let replace = o.replace.as_deref().map(|r| if o.regex { parse_replace(r) } else { vec![Piece::Text(r.to_string())] });
        Ok(Self { re, whole_word: o.whole_word, replace, preserve_case: o.preserve_case })
    }

    /// Streaming non-empty matches in one line (a pattern like `a*` matches the empty string everywhere). Whole word:
    /// the characters next to the match must not be letters, digits or _ (checked here, since regex has no lookaround)
    fn iter_captures<'a>(&'a self, line: &'a str) -> impl Iterator<Item = regex::Captures<'a>> + 'a {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        self.re.captures_iter(line).filter(move |c| {
            let m = c.get(0).unwrap();
            !m.is_empty()
                && (!self.whole_word
                    || (!line[..m.start()].chars().next_back().is_some_and(is_word)
                        && !line[m.end()..].chars().next().is_some_and(is_word)))
        })
    }

    /// Streaming match byte ranges without capture allocation when replacement templates aren't used
    fn iter_ranges<'a>(&'a self, line: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        self.re.find_iter(line).filter_map(move |m| {
            (!m.is_empty()
                && (!self.whole_word
                    || (!line[..m.start()].chars().next_back().is_some_and(is_word)
                        && !line[m.end()..].chars().next().is_some_and(is_word))))
            .then_some((m.start(), m.end()))
        })
    }

    fn replacement(&self, c: &regex::Captures) -> String {
        let Some(pieces) = &self.replace else { return String::new() };
        let out = expand(pieces, c);
        if self.preserve_case {
            preserve_case(c.get(0).unwrap().as_str(), &out)
        } else {
            out
        }
    }
}

/// Parsed replacement pattern
#[derive(Debug, PartialEq)]
pub(super) enum Piece {
    Text(String),
    Group(usize),
    /// \u \l (next character), \U \L (until \E), \E
    Case(char),
}

/// VS Code's replace syntax in regex mode: $0 / $& whole match, $1..$99 groups, $$ a literal $, \n \t \\ escapes,
/// and \u \l \U \L \E to change case
pub(super) fn parse_replace(r: &str) -> Vec<Piece> {
    let mut out = vec![];
    let mut text = String::new();
    let cs: Vec<char> = r.chars().collect();
    let mut i = 0;
    let flush = |text: &mut String, out: &mut Vec<Piece>| {
        if !text.is_empty() {
            out.push(Piece::Text(std::mem::take(text)));
        }
    };
    while i < cs.len() {
        match (cs[i], cs.get(i + 1).copied()) {
            ('$', Some('$')) => {
                text.push('$');
                i += 2;
            }
            ('$', Some('&')) => {
                flush(&mut text, &mut out);
                out.push(Piece::Group(0));
                i += 2;
            }
            ('$', Some(d)) if d.is_ascii_digit() => {
                let mut n = d.to_digit(10).unwrap() as usize;
                i += 2;
                if let Some(d2) = cs.get(i).and_then(|c| c.to_digit(10)) {
                    n = n * 10 + d2 as usize;
                    i += 1;
                }
                flush(&mut text, &mut out);
                out.push(Piece::Group(n));
            }
            ('\\', Some(e @ ('n' | 't' | '\\'))) => {
                text.push(match e {
                    'n' => '\n',
                    't' => '\t',
                    _ => '\\',
                });
                i += 2;
            }
            ('\\', Some(c @ ('u' | 'l' | 'U' | 'L' | 'E'))) => {
                flush(&mut text, &mut out);
                out.push(Piece::Case(c));
                i += 2;
            }
            (c, _) => {
                text.push(c);
                i += 1;
            }
        }
    }
    flush(&mut text, &mut out);
    out
}

pub(super) fn expand(pieces: &[Piece], c: &regex::Captures) -> String {
    let mut out = String::new();
    let (mut once, mut span) = (None::<char>, None::<char>);
    for p in pieces {
        let s = match p {
            Piece::Text(t) => t.clone(),
            // A group number the pattern doesn't have stays as written, as in VS Code
            Piece::Group(n) if *n < c.len() => c.get(*n).map_or(String::new(), |m| m.as_str().to_string()),
            Piece::Group(n) => format!("${n}"),
            Piece::Case('E') => {
                span = None;
                continue;
            }
            Piece::Case(k @ ('U' | 'L')) => {
                span = Some(*k);
                continue;
            }
            Piece::Case(k) => {
                once = Some(*k);
                continue;
            }
        };
        let mut s = match span {
            Some('U') => s.to_uppercase(),
            Some('L') => s.to_lowercase(),
            _ => s,
        };
        if let Some(k) = once.take() {
            let mut it = s.chars();
            if let Some(f) = it.next() {
                let f: String = if k == 'u' { f.to_uppercase().collect() } else { f.to_lowercase().collect() };
                s = f + it.as_str();
            }
        }
        out.push_str(&s);
    }
    out
}

/// VS Code's "preserve case": follow the matched text's case (ALL CAPS, all lower, Capitalized; for words joined by - or _,
/// each part is capitalized when the match's parts are)
pub(super) fn preserve_case(matched: &str, rep: &str) -> String {
    if rep.is_empty() {
        return String::new();
    }
    let has_letter = |s: &str| s.chars().any(char::is_alphabetic);
    if has_letter(matched) && matched == matched.to_uppercase() {
        return rep.to_uppercase();
    }
    if has_letter(matched) && matched == matched.to_lowercase() {
        return rep.to_lowercase();
    }
    let cap = |w: &str| {
        let mut it = w.chars();
        it.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + it.as_str())
    };
    if matched.chars().next().is_some_and(char::is_uppercase) {
        for sep in ['-', '_'] {
            let (m, r): (Vec<&str>, Vec<&str>) = (matched.split(sep).collect(), rep.split(sep).collect());
            if m.len() > 1 && m.len() == r.len() {
                return r
                    .iter()
                    .zip(&m)
                    .map(|(r, m)| if m.chars().next().is_some_and(char::is_uppercase) { cap(r) } else { r.to_string() })
                    .collect::<Vec<_>>()
                    .join(&sep.to_string());
            }
        }
        return cap(rep);
    }
    rep.to_string()
}

/// Lines with their byte offsets, numbered the same way as str::lines (a trailing \r is not part of the line)
fn line_spans(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    text.split_inclusive('\n').map(move |l| {
        let start = at;
        at += l.len();
        let l = l.strip_suffix('\n').unwrap_or(l);
        (start, l.strip_suffix('\r').unwrap_or(l))
    })
}

fn is_safe_rel_path(r: &str) -> bool {
    if r.is_empty() || r.contains('\0') {
        return false;
    }
    if r.split(['/', '\\']).any(|c| c == "..") {
        return false;
    }
    if r.as_bytes().get(1) == Some(&b':') || r.starts_with(['/', '\\']) {
        return false;
    }
    let p = Path::new(r);
    if p.is_absolute() {
        return false;
    }
    !p.components().any(|c| {
        matches!(
            c,
            std::path::Component::Prefix(_)
                | std::path::Component::RootDir
                | std::path::Component::ParentDir
        )
    })
}

fn files_in(dir: &Path, o: &GrepOpts) -> Result<Vec<String>> {
    let include = glob_set(&o.include)?;
    let exclude = glob_set(&o.exclude)?;
    let mut files = match &o.paths {
        Some(p) => p.iter().filter(|r| is_safe_rel_path(r)).cloned().collect(),
        None => file_list(dir).as_ref().clone(),
    };
    files.retain(|rel| !include.as_ref().is_some_and(|g| !g.is_match(rel)) && !exclude.as_ref().is_some_and(|g| g.is_match(rel)));
    Ok(files)
}

/// Content search: under root (git ls-files in a git repo), find lines matching query file by file.
/// The query is literal text unless `regex` is set; matching is per line. Skips binaries and files over 2MB.
/// Each hit is a line: text holds up to 300 characters starting at offset, col/len are the first match within text,
/// and matches lists every match as [column in the line, length, matched text, replacement?] (columns in characters).
/// stat gives [modified, size] per file with hits, which replace uses to make sure the file hasn't changed since.
/// Stops after limit matches
pub fn grep(root: &str, query: &str, o: &GrepOpts, limit: usize) -> Result<Value> {
    let dir = crate::paths::expand(root);
    if !dir.is_dir() {
        return Err(dir_not_found(&dir));
    }
    if query.is_empty() {
        return Ok(json!({ "hits": [], "truncated": false, "files": 0 }));
    }
    let m = Matcher::new(query, o)?;
    let files = files_in(&dir, o)?;
    let dir_canon = std::fs::canonicalize(&dir)?;
    let started = std::time::Instant::now();
    let mut hits = vec![];
    let mut stat = serde_json::Map::new();
    let mut matched_files = 0usize;
    let mut count = 0usize;
    let mut truncated = false;
    'files: for rel in files.iter() {
        // Don't let a single search hang for too long when there are many files
        if started.elapsed() > std::time::Duration::from_secs(8) {
            truncated = true;
            break;
        }
        let meta_owned;
        let text_owned: Cow<'_, str>;
        if let Some(ov) = o.overrides.get(rel.as_str()) {
            meta_owned = None;
            text_owned = Cow::Borrowed(ov.as_str());
        } else {
            if !is_safe_rel_path(rel) {
                continue;
            }
            let full = dir.join(rel);
            let Ok(full_c) = std::fs::canonicalize(&full) else { continue };
            if !full_c.starts_with(&dir_canon) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&full_c) else { continue };
            if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let Ok(buf) = std::fs::read(&full_c) else { continue };
            if buf.iter().take(8000).any(|&b| b == 0) {
                continue;
            }
            meta_owned = Some(meta);
            text_owned = Cow::Owned(String::from_utf8_lossy(&buf).into_owned());
        }
        let text: &str = &text_owned;
        // Only prefilter literal queries against the whole buffer: regex queries use per-line ^/$ after stripping \r
        if !o.regex && !m.re.is_match(text) {
            continue;
        }
        let mut any = false;
        for (i, (_, line)) in line_spans(text).enumerate() {
            if (i & 255) == 0 && started.elapsed() > std::time::Duration::from_secs(8) {
                truncated = true;
                if any {
                    matched_files += 1;
                    if let Some(meta) = meta_owned.as_ref() {
                        stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
                    }
                }
                break 'files;
            }
            let mut list: Vec<Value> = vec![];
            let mut first: Option<(usize, usize)> = None;
            let mut prev_byte = 0usize;
            let mut prev_char = 0usize;
            let mut hit_budget = false;
            if m.replace.is_some() {
                for (idx, c) in m.iter_captures(line).enumerate() {
                    if (idx & 1023) == 1023 && started.elapsed() > std::time::Duration::from_secs(8) {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                    let g = c.get(0).unwrap();
                    let col = prev_char + line[prev_byte..g.start()].chars().count();
                    let mlen = g.as_str().chars().count();
                    prev_byte = g.end();
                    prev_char = col + mlen;
                    if first.is_none() {
                        first = Some((col, mlen));
                    }
                    list.push(json!([col, mlen, g.as_str(), m.replacement(&c)]));
                    count += 1;
                    if count >= limit {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                }
            } else {
                for (idx, (s, e)) in m.iter_ranges(line).enumerate() {
                    if (idx & 1023) == 1023 && started.elapsed() > std::time::Duration::from_secs(8) {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                    let slice = &line[s..e];
                    let col = prev_char + line[prev_byte..s].chars().count();
                    let mlen = slice.chars().count();
                    prev_byte = e;
                    prev_char = col + mlen;
                    if first.is_none() {
                        first = Some((col, mlen));
                    }
                    list.push(json!([col, mlen, slice]));
                    count += 1;
                    if count >= limit {
                        truncated = true;
                        hit_budget = true;
                        break;
                    }
                }
            }
            let Some((ch, first_len)) = first else {
                if hit_budget {
                    if any {
                        matched_files += 1;
                        if let Some(meta) = meta_owned.as_ref() {
                            stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
                        }
                    }
                    break 'files;
                }
                continue;
            };
            // When the match is far into the line, cut off the beginning so the match stays visible
            let start = ch.saturating_sub(60);
            let shown: String = line.chars().skip(start).take(300).collect();
            hits.push(json!({
                "path": rel,
                "line": i + 1,
                "col": ch - start,
                "len": first_len.min(300usize.saturating_sub(ch - start)),
                "offset": start,
                "text": shown,
                "matches": list,
            }));
            any = true;
            if hit_budget || count >= limit {
                truncated = true;
                matched_files += 1;
                if let Some(meta) = meta_owned.as_ref() {
                    stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
                }
                break 'files;
            }
        }
        if any {
            matched_files += 1;
            if let Some(meta) = meta_owned.as_ref() {
                stat.insert(rel.clone(), json!([mtime(meta), meta.len()]));
            }
        }
    }
    Ok(json!({ "hits": hits, "truncated": truncated, "files": matched_files, "stat": stat }))
}

/// One file to replace in
pub struct ReplaceFile {
    /// Relative to root, /-separated
    pub path: String,
    /// [modified, size] seen by grep: if the file changed since, it's skipped rather than overwritten
    pub stat: Option<(i64, u64)>,
    /// Matches to replace as (line, column in characters); None means every match
    pub only: Option<Vec<(usize, usize)>>,
    /// Text to work on instead of the file on disk (the editor's unsaved draft); never written
    pub content: Option<String>,
}

/// Replace matches of query in the given files, as VS Code's search does: only the listed results are replaced.
/// Line endings, BOM and everything outside the matches stay byte for byte. dry_run only returns the new text.
/// Returns per file {path, abs, count, before (when written and under 1MB, for undo), after (dry run), modified, size}
/// plus skipped [{path, reason}]
pub fn replace(root: &str, query: &str, o: &GrepOpts, files: &[ReplaceFile], dry_run: bool) -> Result<Value> {
    let dir = crate::paths::expand(root);
    if !dir.is_dir() {
        return Err(dir_not_found(&dir));
    }
    if query.is_empty() || o.replace.is_none() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.missingQueryOrReplace",
            "Search query or replacement text is required",
        )
        .into());
    }
    let m = Matcher::new(query, o)?;
    let dir_canon = std::fs::canonicalize(&dir)?;
    let (mut done, mut skipped) = (vec![], vec![]);
    let mut skip = |path: &str, reason: &str, detail: Option<ErrorDetail>| {
        let mut obj = json!({ "path": path, "reason": reason });
        if let Some(d) = detail {
            obj["reasonDetail"] = json!(d);
        }
        skipped.push(obj);
    };
    for f in files {
        if !is_safe_rel_path(&f.path) {
            skip(&f.path, "Invalid path", Some(ErrorDetail::new("fs.invalidPath")));
            continue;
        }
        let full = dir.join(&f.path);
        let target_path = if f.content.is_some() {
            full.clone()
        } else {
            let Ok(full_c) = std::fs::canonicalize(&full) else {
                skip(&f.path, "File not found", Some(ErrorDetail::new("fs.replaceNotFound")));
                continue;
            };
            if !full_c.starts_with(&dir_canon) {
                skip(&f.path, "Invalid path", Some(ErrorDetail::new("fs.invalidPath")));
                continue;
            }
            full_c
        };
        let text = match &f.content {
            Some(t) => t.clone(),
            None => {
                let Ok(meta) = std::fs::metadata(&target_path) else {
                    skip(&f.path, "File not found", Some(ErrorDetail::new("fs.replaceNotFound")));
                    continue;
                };
                if f.stat.is_some_and(|(t, n)| t != mtime(&meta) || n != meta.len()) {
                    skip(
                        &f.path,
                        "File was modified after search",
                        Some(ErrorDetail::new("fs.modifiedAfterSearch")),
                    );
                    continue;
                }
                if meta.len() > 2 * 1024 * 1024 {
                    skip(&f.path, "File exceeds 2MB", Some(ErrorDetail::new("fs.fileExceeds2Mb")));
                    continue;
                }
                let Ok(buf) = std::fs::read(&target_path) else {
                    skip(&f.path, "Failed to read file", Some(ErrorDetail::new("fs.readFailed")));
                    continue;
                };
                match String::from_utf8(buf) {
                    Ok(t) if !t.as_bytes().iter().take(8000).any(|&b| b == 0) => t,
                    _ => {
                        skip(
                            &f.path,
                            "Not valid UTF-8 text",
                            Some(ErrorDetail::new("fs.notUtf8Text")),
                        );
                        continue;
                    }
                }
            }
        };
        let only_set: Option<HashSet<(usize, usize)>> = f.only.as_ref().map(|v| v.iter().copied().collect());
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        let mut count = 0;
        for (i, (at, line)) in line_spans(&text).enumerate() {
            let mut prev_byte = 0usize;
            let mut prev_char = 0usize;
            for c in m.iter_captures(line) {
                let g = c.get(0).unwrap();
                if let Some(only) = &only_set {
                    let col = prev_char + line[prev_byte..g.start()].chars().count();
                    prev_byte = g.start();
                    prev_char = col;
                    if !only.contains(&(i + 1, col)) {
                        continue;
                    }
                }
                out.push_str(&text[last..at + g.start()]);
                out.push_str(&m.replacement(&c));
                last = at + g.end();
                count += 1;
            }
        }
        out.push_str(&text[last..]);
        // Asked-for matches that are no longer there: the file or draft changed since search
        if only_set.as_ref().is_some_and(|o| o.len() != count) {
            skip(
                &f.path,
                "File was modified after search",
                Some(ErrorDetail::new("fs.modifiedAfterSearch")),
            );
            continue;
        }
        let abs = strip_verbatim(&target_path.display().to_string());
        if dry_run || f.content.is_some() {
            done.push(json!({ "path": f.path, "abs": abs, "count": count, "before": text, "after": out }));
            continue;
        }
        if count == 0 {
            continue;
        }
        let (t, n) = match f.stat {
            Some(s) => (Some(s.0), Some(s.1)),
            None => (None, None),
        };
        match write(&abs, &out, t, n, false) {
            Ok(r) => done.push(json!({
                "path": f.path,
                "abs": abs,
                "count": count,
                "before": if text.len() <= 2 * 1024 * 1024 { Some(text) } else { None },
                "modified": r["modified"],
                "size": r["size"],
            })),
            Err(e) => {
                let detail = e.downcast_ref::<AppError>().and_then(|ae| ae.detail.clone());
                skip(&f.path, &e.to_string(), detail);
            }
        }
    }
    Ok(json!({ "files": done, "skipped": skipped }))
}
