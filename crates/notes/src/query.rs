//! Obsidian-compatible Search Pro query parser and two-stage search evaluator.
//!
//! Supported syntax:
//! - Boolean grouping & negation: `(A OR B) C`, `-term`, `-(A OR B)`, uppercase `OR`, implicit `AND`
//! - Quoted phrases: `"exact phrase"`
//! - Regular expressions: `/pattern/` and `/pattern/im` (bounded NFA size)
//! - Case modifiers: `match-case:<expr>`, `ignore-case:<expr>`, plus global `case_sensitive` flag
//! - Metadata operators: `tag:#foo`, `path:...`, `file:...`, `content:...`, `[prop]`, `[prop:val]`
//! - Structural operators: `line:(...)`, `block:(...)`, `section:(...)`, `task:`, `task-todo:`, `task-done:`
//!
//! Execution pipeline:
//! - **Stage 1**: Pure metadata queries skip FTS5 and filter `VaultIndex` in memory; queries with
//!   3+ char literals use `notes-search.db` FTS5 `trigram` for sub-millisecond candidate recall;
//!   shorter literals use in-memory `VaultIndex` pre-filtering before touching disk.
//! - **Stage 2**: Narrowed candidate files are read on demand from disk in original case to run
//!   exact case-sensitive / regex / `line:` / `block:` / `section:` / `task:` verification and
//!   extract 1-based physical line matches with UTF-16 highlight offsets.

use crate::canvas;
use crate::html;
use crate::markdown::{parse_checkbox_line, split_frontmatter};
use crate::notebook;
use crate::search_db::{fts_trigram_term, SearchDb};
use crate::types::{NoteMeta, NoteSessionLink, SearchHit, SearchLineMatch, VaultConfig};
use crate::vault::{nfc_lower, resolve_in_vault, strip_note_ext, IndexedNote, VaultIndex};
use anyhow::{bail, Result};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use yi_proto::{error_codes, AppError};

const MAX_QUERY_DEPTH: usize = 16;
const MAX_REGEX_BYTES: usize = 1 << 20; // 1 MiB NFA cap prevents ReDoS/OOM
const MAX_LINE_MATCHES_PER_NOTE: usize = 15;
const MAX_FTS_INDEXED_BYTES: usize = 256 * 1024;
const MAX_LINE_DISPLAY_CHARS: usize = 260;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseOverride {
    Inherit,
    Sensitive,
    Insensitive,
}

impl CaseOverride {
    fn literal_cs(self, global_cs: bool) -> bool {
        match self {
            Self::Inherit => global_cs,
            Self::Sensitive => true,
            Self::Insensitive => false,
        }
    }

    fn regex_default_cs(self) -> bool {
        match self {
            Self::Inherit | Self::Sensitive => true,
            Self::Insensitive => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFilter {
    Any,
    Todo,
    Done,
}

#[derive(Debug, Clone)]
pub enum ValueMatcher {
    Literal {
        value: String,
        case_sensitive: bool,
        ci_regex: Option<Arc<Regex>>,
    },
    Regex {
        pattern: String,
        regex: Arc<Regex>,
    },
}

impl ValueMatcher {
    fn from_literal(value: String, case_sensitive: bool) -> Result<Self> {
        let ci_regex = if !case_sensitive && !value.is_empty() {
            Some(compile_ci_literal_regex(&value)?)
        } else {
            None
        };
        Ok(Self::Literal {
            value,
            case_sensitive,
            ci_regex,
        })
    }

    fn from_regex(pattern: String, flags: &str, default_case_sensitive: bool) -> Result<Self> {
        let has_i = flags.contains('i');
        let has_m = flags.contains('m');
        let ci = if has_i { true } else { !default_case_sensitive };
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(ci)
            .multi_line(has_m)
            .size_limit(MAX_REGEX_BYTES)
            .build()
            .map_err(|e| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidSearchRegex",
                    format!("Invalid search regex /{pattern}/: {e}"),
                )
            })?;
        Ok(Self::Regex {
            pattern,
            regex: Arc::new(re),
        })
    }

    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Literal {
                value,
                case_sensitive,
                ci_regex,
            } => {
                if value.is_empty() {
                    return true;
                }
                if *case_sensitive {
                    text.contains(value.as_str())
                } else if let Some(re) = ci_regex {
                    re.is_match(text)
                } else {
                    nfc_lower(text).contains(&nfc_lower(value))
                }
            }
            Self::Regex { regex, .. } => regex.is_match(text),
        }
    }

    /// Find all UTF-16 code-unit highlight spans `[start, end]` in `line`.
    fn find_utf16_ranges(&self, line: &str, out: &mut Vec<[usize; 2]>) {
        match self {
            Self::Literal {
                value,
                case_sensitive,
                ci_regex,
            } => {
                if value.is_empty() {
                    return;
                }
                if *case_sensitive {
                    for (b_start, matched) in line.match_indices(value.as_str()) {
                        let b_end = b_start + matched.len();
                        out.push([byte_to_utf16(line, b_start), byte_to_utf16(line, b_end)]);
                        if out.len() >= 16 {
                            break;
                        }
                    }
                } else if let Some(re) = ci_regex {
                    for m in re.find_iter(line) {
                        if m.end() > m.start() {
                            out.push([byte_to_utf16(line, m.start()), byte_to_utf16(line, m.end())]);
                            if out.len() >= 16 {
                                break;
                            }
                        }
                    }
                }
            }
            Self::Regex { regex, .. } => {
                for m in regex.find_iter(line) {
                    if m.end() > m.start() {
                        out.push([byte_to_utf16(line, m.start()), byte_to_utf16(line, m.end())]);
                        if out.len() >= 16 {
                            break;
                        }
                    }
                }
            }
        }
    }

    fn literal_str(&self) -> Option<&str> {
        match self {
            Self::Literal { value, .. } => Some(value.as_str()),
            Self::Regex { .. } => None,
        }
    }
}

fn compile_ci_literal_regex(lit: &str) -> Result<Arc<Regex>> {
    let re = RegexBuilder::new(&regex::escape(lit))
        .case_insensitive(true)
        .size_limit(MAX_REGEX_BYTES)
        .build()
        .map_err(|e| anyhow::anyhow!("compile literal regex: {e}"))?;
    Ok(Arc::new(re))
}

fn byte_to_utf16(s: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(s.len());
    s[..clamped].encode_utf16().count()
}

#[derive(Debug, Clone)]
pub enum SearchTerm {
    Text(ValueMatcher),
    Tag {
        tag: String,
        case_sensitive: bool,
    },
    Path(ValueMatcher),
    File(ValueMatcher),
    Content(Box<QueryExpr>),
    Prop {
        key: String,
        value: Option<ValueMatcher>,
    },
    Line(Box<QueryExpr>),
    Block(Box<QueryExpr>),
    Section(Box<QueryExpr>),
    Task {
        filter: TaskFilter,
        expr: Option<Box<QueryExpr>>,
    },
}

#[derive(Debug, Clone)]
pub enum QueryExpr {
    And(Vec<QueryExpr>),
    Or(Vec<QueryExpr>),
    Not(Box<QueryExpr>),
    Term(SearchTerm),
}

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub regex_mode: bool,
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub total_notes: usize,
    pub total_matches: usize,
}

// ---------------------------------------------------------------------------
// Recursive-descent Obsidian Search Parser
// ---------------------------------------------------------------------------

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    global_cs: bool,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, global_cs: bool) -> Self {
        Self {
            src,
            pos: 0,
            global_cs,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek_char() {
            if c.is_whitespace() {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_or(&mut self, case_ov: CaseOverride, depth: usize) -> Result<Option<QueryExpr>> {
        if depth > MAX_QUERY_DEPTH {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.queryTooDeep",
                "Search query nesting is too deep",
            ));
        }
        let mut branches = Vec::new();
        if let Some(first) = self.parse_and(case_ov, depth)? {
            branches.push(first);
        }
        loop {
            self.skip_ws();
            if self.consume_or_keyword() {
                if let Some(next) = self.parse_and(case_ov, depth)? {
                    branches.push(next);
                }
            } else {
                break;
            }
        }
        Ok(match branches.len() {
            0 => None,
            1 => Some(branches.pop().unwrap()),
            _ => Some(QueryExpr::Or(branches)),
        })
    }

    fn consume_or_keyword(&mut self) -> bool {
        let rest = self.rest();
        if let Some(after) = rest.strip_prefix("OR") {
            let boundary = after
                .chars()
                .next()
                .map(|c| c.is_whitespace() || c == '(' || c == '"')
                .unwrap_or(true);
            if boundary {
                self.pos += 2;
                return true;
            }
        }
        false
    }

    fn peek_or_keyword(&self) -> bool {
        let rest = self.rest();
        if let Some(after) = rest.strip_prefix("OR") {
            after
                .chars()
                .next()
                .map(|c| c.is_whitespace() || c == '(' || c == '"')
                .unwrap_or(true)
        } else {
            false
        }
    }

    fn parse_and(&mut self, case_ov: CaseOverride, depth: usize) -> Result<Option<QueryExpr>> {
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.is_eof() || self.peek_or_keyword() {
                break;
            }
            if self.peek_char() == Some(')') {
                if depth > 0 {
                    break;
                }
                // Ignore unmatched stray `)` at top level instead of dropping trailing query terms
                self.pos += 1;
                continue;
            }
            let before = self.pos;
            if let Some(item) = self.parse_unary(case_ov, depth)? {
                items.push(item);
            } else if self.pos == before {
                break;
            }
        }
        Ok(match items.len() {
            0 => None,
            1 => Some(items.pop().unwrap()),
            _ => Some(QueryExpr::And(items)),
        })
    }

    fn parse_unary(&mut self, case_ov: CaseOverride, depth: usize) -> Result<Option<QueryExpr>> {
        self.skip_ws();
        if self.peek_char() == Some('-') {
            let after_dash = &self.rest()[1..];
            let starts_term = after_dash
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace() && c != ')');
            if starts_term {
                self.pos += 1;
                if let Some(inner) = self.parse_atom(case_ov, depth + 1)? {
                    return Ok(Some(QueryExpr::Not(Box::new(inner))));
                }
                return Ok(None);
            }
        }
        self.parse_atom(case_ov, depth)
    }

    fn parse_atom(&mut self, case_ov: CaseOverride, depth: usize) -> Result<Option<QueryExpr>> {
        if depth > MAX_QUERY_DEPTH {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.queryTooDeep",
                "Search query nesting is too deep",
            ));
        }
        self.skip_ws();
        let Some(ch) = self.peek_char() else {
            return Ok(None);
        };
        if ch == ')' {
            return Ok(None);
        }
        let lit_cs = case_ov.literal_cs(self.global_cs);
        let re_cs = case_ov.regex_default_cs();
        if ch == '(' {
            self.pos += 1;
            let inner = self.parse_or(case_ov, depth + 1)?;
            self.skip_ws();
            if self.peek_char() == Some(')') {
                self.pos += 1;
            }
            return Ok(inner);
        }
        if ch == '[' {
            if let Some(prop_expr) = self.try_parse_property(case_ov)? {
                return Ok(Some(prop_expr));
            }
        }
        if ch == '"' {
            let phrase = self.read_quoted();
            if phrase.is_empty() {
                return Ok(None);
            }
            return Ok(Some(QueryExpr::Term(SearchTerm::Text(
                ValueMatcher::from_literal(phrase, lit_cs)?,
            ))));
        }
        if ch == '/' {
            if let Some((pat, flags)) = self.try_read_regex() {
                return Ok(Some(QueryExpr::Term(SearchTerm::Text(
                    ValueMatcher::from_regex(pat, &flags, re_cs)?,
                ))));
            }
        }

        // Check for known operator prefix `<op>:`
        if let Some((op, op_end)) = self.peek_operator() {
            let op_low = op.to_ascii_lowercase();
            match op_low.as_str() {
                "match-case" => {
                    self.pos = op_end;
                    return self.parse_scoped_arg(CaseOverride::Sensitive, depth + 1);
                }
                "ignore-case" => {
                    self.pos = op_end;
                    return self.parse_scoped_arg(CaseOverride::Insensitive, depth + 1);
                }
                "tag" => {
                    self.pos = op_end;
                    let raw = self.read_value_string();
                    let clean = raw.trim().trim_start_matches('#').trim().to_string();
                    if clean.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(QueryExpr::Term(SearchTerm::Tag {
                        tag: clean,
                        case_sensitive: lit_cs,
                    })));
                }
                "path" => {
                    self.pos = op_end;
                    let Some(m) = self.read_value_matcher(case_ov)? else {
                        return Ok(None);
                    };
                    return Ok(Some(QueryExpr::Term(SearchTerm::Path(m))));
                }
                "file" => {
                    self.pos = op_end;
                    let Some(m) = self.read_value_matcher(case_ov)? else {
                        return Ok(None);
                    };
                    return Ok(Some(QueryExpr::Term(SearchTerm::File(m))));
                }
                "content" => {
                    self.pos = op_end;
                    let Some(inner) = self.parse_scoped_arg(case_ov, depth + 1)? else {
                        return Ok(None);
                    };
                    return Ok(Some(QueryExpr::Term(SearchTerm::Content(Box::new(inner)))));
                }
                "line" => {
                    self.pos = op_end;
                    let Some(inner) = self.parse_scoped_arg(case_ov, depth + 1)? else {
                        return Ok(None);
                    };
                    return Ok(Some(QueryExpr::Term(SearchTerm::Line(Box::new(inner)))));
                }
                "block" => {
                    self.pos = op_end;
                    let Some(inner) = self.parse_scoped_arg(case_ov, depth + 1)? else {
                        return Ok(None);
                    };
                    return Ok(Some(QueryExpr::Term(SearchTerm::Block(Box::new(inner)))));
                }
                "section" => {
                    self.pos = op_end;
                    let Some(inner) = self.parse_scoped_arg(case_ov, depth + 1)? else {
                        return Ok(None);
                    };
                    return Ok(Some(QueryExpr::Term(SearchTerm::Section(Box::new(inner)))));
                }
                "task" | "task-todo" | "task-done" => {
                    self.pos = op_end;
                    let filter = match op_low.as_str() {
                        "task-todo" => TaskFilter::Todo,
                        "task-done" => TaskFilter::Done,
                        _ => TaskFilter::Any,
                    };
                    // Bare `task-todo:` followed immediately by whitespace, `)`, or EOF matches any matching task line
                    let inner = match self.peek_char() {
                        None | Some(')') => None,
                        Some(c) if c.is_whitespace() => None,
                        _ => self.parse_scoped_arg(case_ov, depth + 1)?.map(Box::new),
                    };
                    return Ok(Some(QueryExpr::Term(SearchTerm::Task {
                        filter,
                        expr: inner,
                    })));
                }
                _ => {}
            }
        }

        // Plain bare word
        let word = self.read_bare_word();
        if word.is_empty() {
            return Ok(None);
        }
        Ok(Some(QueryExpr::Term(SearchTerm::Text(
            ValueMatcher::from_literal(word, lit_cs)?,
        ))))
    }

    fn parse_scoped_arg(&mut self, case_ov: CaseOverride, depth: usize) -> Result<Option<QueryExpr>> {
        match self.peek_char() {
            None | Some(')') => Ok(None),
            Some(c) if c.is_whitespace() => Ok(None),
            _ => self.parse_unary(case_ov, depth),
        }
    }

    fn peek_operator(&self) -> Option<(&'a str, usize)> {
        let rest = self.rest();
        for (i, c) in rest.char_indices() {
            if c == ':' {
                if i == 0 {
                    return None;
                }
                return Some((&rest[..i], self.pos + i + 1));
            }
            if !(c.is_ascii_alphanumeric() || c == '-') {
                return None;
            }
            if i + c.len_utf8() > 16 {
                return None;
            }
        }
        None
    }

    fn try_parse_property(&mut self, case_ov: CaseOverride) -> Result<Option<QueryExpr>> {
        let save = self.pos;
        if self.peek_char() != Some('[') {
            return Ok(None);
        }
        let lit_cs = case_ov.literal_cs(self.global_cs);
        let re_cs = case_ov.regex_default_cs();
        self.pos += 1;
        // Read key up to `:` or `]`
        let key_start = self.pos;
        let mut sep: Option<char> = None;
        while let Some(c) = self.peek_char() {
            if c == ':' || c == ']' {
                sep = Some(c);
                break;
            }
            if c == '\n' || c == '[' {
                self.pos = save;
                return Ok(None);
            }
            self.pos += c.len_utf8();
        }
        let key = self.src[key_start..self.pos].trim().to_string();
        if key.is_empty() || sep.is_none() {
            self.pos = save;
            return Ok(None);
        }
        if sep == Some(']') {
            self.pos += 1;
            return Ok(Some(QueryExpr::Term(SearchTerm::Prop { key, value: None })));
        }
        // Consumed `:`
        self.pos += 1;
        self.skip_ws();
        let matcher = if self.peek_char() == Some(']') {
            None
        } else if self.peek_char() == Some('"') {
            let v = self.read_quoted();
            if v.is_empty() {
                None
            } else {
                Some(ValueMatcher::from_literal(v, lit_cs)?)
            }
        } else if self.peek_char() == Some('/') {
            if let Some((pat, flags)) = self.try_read_regex() {
                Some(ValueMatcher::from_regex(pat, &flags, re_cs)?)
            } else {
                let raw = self.read_until_bracket();
                if raw.is_empty() {
                    None
                } else {
                    Some(ValueMatcher::from_literal(raw, lit_cs)?)
                }
            }
        } else {
            let raw = self.read_until_bracket();
            if raw.is_empty() {
                None
            } else {
                Some(ValueMatcher::from_literal(raw, lit_cs)?)
            }
        };
        self.skip_ws();
        if self.peek_char() == Some(']') {
            self.pos += 1;
        }
        Ok(Some(QueryExpr::Term(SearchTerm::Prop {
            key,
            value: matcher,
        })))
    }

    fn read_until_bracket(&mut self) -> String {
        let start = self.pos;
        while let Some(c) = self.peek_char() {
            if c == ']' {
                break;
            }
            self.pos += c.len_utf8();
        }
        self.src[start..self.pos].trim().to_string()
    }

    fn read_quoted(&mut self) -> String {
        if self.peek_char() != Some('"') {
            return String::new();
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(c) = self.peek_char() {
            self.pos += c.len_utf8();
            if c == '"' {
                break;
            }
            if c == '\\' {
                if let Some(next) = self.peek_char() {
                    self.pos += next.len_utf8();
                    out.push(next);
                    continue;
                }
            }
            out.push(c);
        }
        out
    }

    fn try_read_regex(&mut self) -> Option<(String, String)> {
        if self.peek_char() != Some('/') {
            return None;
        }
        let save = self.pos;
        self.pos += 1;
        let mut pat = String::new();
        let mut closed = false;
        while let Some(c) = self.peek_char() {
            self.pos += c.len_utf8();
            if c == '/' {
                closed = true;
                break;
            }
            if c == '\\' {
                pat.push('\\');
                if let Some(next) = self.peek_char() {
                    self.pos += next.len_utf8();
                    pat.push(next);
                }
                continue;
            }
            pat.push(c);
        }
        if !closed || pat.is_empty() {
            self.pos = save;
            return None;
        }
        let mut flags = String::new();
        while let Some(c) = self.peek_char() {
            if matches!(c, 'i' | 'm' | 'g' | 'u') {
                flags.push(c);
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
        Some((pat, flags))
    }

    fn read_value_string(&mut self) -> String {
        if self.peek_char() == Some('"') {
            self.read_quoted()
        } else {
            self.read_bare_word()
        }
    }

    fn read_value_matcher(&mut self, case_ov: CaseOverride) -> Result<Option<ValueMatcher>> {
        let lit_cs = case_ov.literal_cs(self.global_cs);
        let re_cs = case_ov.regex_default_cs();
        match self.peek_char() {
            None | Some(')') => Ok(None),
            Some(c) if c.is_whitespace() => Ok(None),
            Some('"') => {
                let s = self.read_quoted();
                if s.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(ValueMatcher::from_literal(s, lit_cs)?))
                }
            }
            Some('/') => {
                if let Some((pat, flags)) = self.try_read_regex() {
                    return Ok(Some(ValueMatcher::from_regex(pat, &flags, re_cs)?));
                }
                let w = self.read_bare_word();
                if w.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(ValueMatcher::from_literal(w, lit_cs)?))
                }
            }
            _ => {
                let w = self.read_bare_word();
                if w.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(ValueMatcher::from_literal(w, lit_cs)?))
                }
            }
        }
    }

    fn read_bare_word(&mut self) -> String {
        let start = self.pos;
        while let Some(c) = self.peek_char() {
            if c.is_whitespace() || c == ')' || c == '(' {
                break;
            }
            self.pos += c.len_utf8();
        }
        self.src[start..self.pos].to_string()
    }
}

pub fn parse_query(raw: &str, opts: &SearchOptions) -> Result<Option<QueryExpr>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if opts.regex_mode {
        // Toolbar `.*` regex mode treats the entire input as a single regex pattern
        let m = ValueMatcher::from_regex(trimmed.to_string(), "", opts.case_sensitive)?;
        return Ok(Some(QueryExpr::Term(SearchTerm::Text(m))));
    }
    let mut parser = Parser::new(trimmed, opts.case_sensitive);
    parser.parse_or(CaseOverride::Inherit, 0)
}

// ---------------------------------------------------------------------------
// Stage 1: Query Planning (Metadata Pruning + FTS5 Trigram Prefilter)
// ---------------------------------------------------------------------------

fn expr_needs_disk_body(expr: &QueryExpr) -> bool {
    match expr {
        QueryExpr::And(xs) | QueryExpr::Or(xs) => xs.iter().any(expr_needs_disk_body),
        QueryExpr::Not(x) => expr_needs_disk_body(x),
        QueryExpr::Term(term) => match term {
            SearchTerm::Tag { .. } | SearchTerm::Path(_) | SearchTerm::File(_) | SearchTerm::Prop { .. } => false,
            SearchTerm::Text(_)
            | SearchTerm::Content(_)
            | SearchTerm::Line(_)
            | SearchTerm::Block(_)
            | SearchTerm::Section(_)
            | SearchTerm::Task { .. } => true,
        },
    }
}

/// Build an FTS5 `trigram` boolean prefilter string when all required branches yield indexable >=3-char literals.
/// Returns `None` if an `OR` branch or regex/negation cannot be safely narrowed via FTS5.
pub fn build_fts_prefilter(expr: &QueryExpr) -> Option<String> {
    match expr {
        QueryExpr::Not(_) => None,
        QueryExpr::And(xs) => {
            let parts: Vec<String> = xs.iter().filter_map(build_fts_prefilter).collect();
            if parts.is_empty() {
                None
            } else if parts.len() == 1 {
                Some(parts[0].clone())
            } else {
                Some(format!("({})", parts.join(" AND ")))
            }
        }
        QueryExpr::Or(xs) => {
            // Only emit FTS OR if EVERY branch has an FTS constraint (never drop valid matches!)
            let mut parts = Vec::with_capacity(xs.len());
            for child in xs {
                parts.push(build_fts_prefilter(child)?);
            }
            if parts.is_empty() {
                None
            } else if parts.len() == 1 {
                Some(parts[0].clone())
            } else {
                Some(format!("({})", parts.join(" OR ")))
            }
        }
        QueryExpr::Term(term) => match term {
            SearchTerm::Text(m) => m.literal_str().and_then(fts_trigram_term),
            SearchTerm::Content(inner)
            | SearchTerm::Line(inner)
            | SearchTerm::Block(inner)
            | SearchTerm::Section(inner) => build_fts_prefilter(inner),
            SearchTerm::Task {
                expr: Some(inner), ..
            } => build_fts_prefilter(inner),
            SearchTerm::Task { expr: None, .. }
            | SearchTerm::Tag { .. }
            | SearchTerm::Path(_)
            | SearchTerm::File(_)
            | SearchTerm::Prop { .. } => None,
        },
    }
}

/// Kleene 3-valued metadata pre-evaluation against in-memory `IndexedNote` (no disk I/O).
/// Returns `Some(false)` to prune non-matching notes immediately, `Some(true)` if definitely
/// matched by metadata alone, or `None` if body inspection is still needed.
fn prefilter_metadata(expr: &QueryExpr, rel_path: &str, note: &IndexedNote) -> Option<bool> {
    match expr {
        QueryExpr::And(xs) => {
            let mut all_true = true;
            for c in xs {
                match prefilter_metadata(c, rel_path, note) {
                    Some(false) => return Some(false),
                    None => all_true = false,
                    Some(true) => {}
                }
            }
            if all_true {
                Some(true)
            } else {
                None
            }
        }
        QueryExpr::Or(xs) => {
            let mut all_false = true;
            for c in xs {
                match prefilter_metadata(c, rel_path, note) {
                    Some(true) => return Some(true),
                    None => all_false = false,
                    Some(false) => {}
                }
            }
            if all_false {
                Some(false)
            } else {
                None
            }
        }
        QueryExpr::Not(inner) => prefilter_metadata(inner, rel_path, note).map(|b| !b),
        QueryExpr::Term(term) => match term {
            SearchTerm::Tag {
                tag,
                case_sensitive,
            } => Some(matches_tag(&note.meta.tags, tag, *case_sensitive)),
            SearchTerm::Path(m) => Some(m.is_match(rel_path)),
            SearchTerm::File(m) => Some(matches_file(rel_path, &note.meta, m)),
            SearchTerm::Prop { key, value } => Some(matches_property(note, key, value.as_ref())),
            SearchTerm::Task { filter, expr } => {
                let has_bucket = match filter {
                    TaskFilter::Any => note.meta.checks_total > 0,
                    TaskFilter::Todo => note.meta.checks_total > note.meta.checks_done,
                    TaskFilter::Done => note.meta.checks_done > 0,
                };
                if !has_bucket {
                    Some(false)
                } else if expr.is_none() {
                    Some(true)
                } else {
                    None
                }
            }
            SearchTerm::Text(m) => {
                // Fast negative pruning via in-memory lowered fields (only when body_lower is not truncated)
                if !is_indexed_body_truncated(note) {
                    if let Some(lit) = m.literal_str() {
                        let needle = nfc_lower(lit);
                        if !needle.is_empty() && !note_contains_lower_literal(rel_path, note, &needle) {
                            return Some(false);
                        }
                    }
                }
                None
            }
            SearchTerm::Content(inner)
            | SearchTerm::Line(inner)
            | SearchTerm::Block(inner)
            | SearchTerm::Section(inner) => {
                if !is_indexed_body_truncated(note)
                    && !subtree_can_match_memory_body(inner, &note.body_lower)
                {
                    return Some(false);
                }
                None
            }
        },
    }
}

fn is_indexed_body_truncated(note: &IndexedNote) -> bool {
    if note.body_lower.len() >= MAX_FTS_INDEXED_BYTES {
        return true;
    }
    if note.meta.doc_kind == "notebook" && note.body_lower.len() >= notebook::MAX_NOTEBOOK_INDEX_BYTES {
        return true;
    }
    false
}

fn note_contains_lower_literal(rel_path: &str, note: &IndexedNote, needle_low: &str) -> bool {
    if note.body_lower.contains(needle_low)
        || note.title_lower.contains(needle_low)
        || nfc_lower(rel_path).contains(needle_low)
        || note.aliases_lower.iter().any(|a| a.contains(needle_low))
        || note
            .meta
            .project
            .as_ref()
            .is_some_and(|p| nfc_lower(p).contains(needle_low))
    {
        return true;
    }
    let bare_tag = needle_low.trim_start_matches('#');
    if !bare_tag.is_empty()
        && note
            .meta
            .tags
            .iter()
            .any(|t| nfc_lower(t).contains(bare_tag))
    {
        return true;
    }
    false
}

/// Conservative check: returns `false` ONLY when `body_lower` provably cannot satisfy `expr`.
fn subtree_can_match_memory_body(expr: &QueryExpr, body_lower: &str) -> bool {
    match expr {
        QueryExpr::Not(_) => true,
        QueryExpr::And(xs) => xs.iter().all(|c| subtree_can_match_memory_body(c, body_lower)),
        QueryExpr::Or(xs) => xs.iter().any(|c| subtree_can_match_memory_body(c, body_lower)),
        QueryExpr::Term(term) => match term {
            SearchTerm::Text(m) => match m.literal_str() {
                Some(lit) => {
                    let low = nfc_lower(lit);
                    low.is_empty() || body_lower.contains(&low)
                }
                None => true,
            },
            SearchTerm::Content(inner)
            | SearchTerm::Line(inner)
            | SearchTerm::Block(inner)
            | SearchTerm::Section(inner) => subtree_can_match_memory_body(inner, body_lower),
            SearchTerm::Task {
                expr: Some(inner), ..
            } => subtree_can_match_memory_body(inner, body_lower),
            _ => true,
        },
    }
}

fn matches_tag(tags: &[String], wanted: &str, case_sensitive: bool) -> bool {
    let w = wanted.trim_start_matches('#');
    if w.is_empty() {
        return false;
    }
    let w_cmp = if case_sensitive {
        w.to_string()
    } else {
        nfc_lower(w)
    };
    let prefix = format!("{w_cmp}/");
    tags.iter().any(|t| {
        let clean = t.trim_start_matches('#');
        let tc = if case_sensitive {
            clean.to_string()
        } else {
            nfc_lower(clean)
        };
        tc == w_cmp || tc.starts_with(&prefix)
    })
}

fn matches_file(rel_path: &str, meta: &NoteMeta, m: &ValueMatcher) -> bool {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let stem = strip_note_ext(file_name);
    m.is_match(file_name) || m.is_match(stem) || m.is_match(&meta.title)
}

fn matches_property(note: &IndexedNote, key: &str, value: Option<&ValueMatcher>) -> bool {
    let key_low = key.trim().to_ascii_lowercase();
    if key_low.is_empty() {
        return false;
    }
    // Check YAML properties map (case-insensitive key match)
    let mut found_vals: Vec<String> = Vec::new();
    let mut key_present = false;
    for (k, v) in &note.properties {
        if k.to_ascii_lowercase() == key_low {
            key_present = true;
            collect_json_strings(v, &mut found_vals);
        }
    }
    // Also support canonical metadata aliases (`tag`/`tags`, `alias`/`aliases`, `status`, `priority`, `project`, `due`, `title`, `pinned`)
    if !key_present {
        match key_low.as_str() {
            "tag" | "tags" if !note.meta.tags.is_empty() => {
                key_present = true;
                found_vals.extend(note.meta.tags.iter().cloned());
            }
            "alias" | "aliases" if !note.meta.aliases.is_empty() => {
                key_present = true;
                found_vals.extend(note.meta.aliases.iter().cloned());
            }
            "status" => {
                if let Some(s) = &note.meta.status {
                    key_present = true;
                    found_vals.push(s.clone());
                }
            }
            "priority" => {
                if let Some(p) = &note.meta.priority {
                    key_present = true;
                    found_vals.push(p.clone());
                }
            }
            "project" => {
                if let Some(p) = &note.meta.project {
                    key_present = true;
                    found_vals.push(p.clone());
                }
            }
            "due" => {
                if let Some(d) = &note.meta.due {
                    key_present = true;
                    found_vals.push(d.clone());
                }
            }
            "title" => {
                key_present = true;
                found_vals.push(note.meta.title.clone());
            }
            "pinned" if note.meta.pinned => {
                key_present = true;
                found_vals.push("true".into());
            }
            _ => {}
        }
    }
    if !key_present {
        return false;
    }
    match value {
        None => true,
        Some(matcher) => found_vals.iter().any(|s| matcher.is_match(s)),
    }
}

fn collect_json_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Null => {}
        Value::String(s) => out.push(s.clone()),
        Value::Bool(b) => out.push(if *b { "true" } else { "false" }.into()),
        Value::Number(n) => out.push(n.to_string()),
        Value::Array(arr) => {
            for item in arr {
                collect_json_strings(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_json_strings(item, out);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Stage 2: Exact Case-Preserving Document Decomposition & AST Evaluation
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct DocLine {
    /// 1-based physical file line (or 1-based cell index + 1 for notebooks)
    line_no: usize,
    text: String,
    cell_index: Option<usize>,
    cell_line: Option<usize>,
    task_state: Option<bool>,
}

#[derive(Debug)]
struct ParsedSearchDoc {
    lines: Vec<DocLine>,
    /// Contiguous block spans `[start, end)` indexing into `lines`
    blocks: Vec<(usize, usize)>,
    /// Hierarchical heading section spans `[start, end)` indexing into `lines`
    sections: Vec<(usize, usize)>,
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

fn parse_atx_heading_level(line: &str) -> Option<u8> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.starts_with(' ') || rest.starts_with('\t') {
        Some(hashes as u8)
    } else {
        None
    }
}

fn parse_task_line_state(line: &str) -> Option<bool> {
    parse_checkbox_line(line)
}

fn build_markdown_search_doc(raw: &str) -> ParsedSearchDoc {
    let (_fm, body, fm_lines, _) = split_frontmatter(raw);
    let mut lines = Vec::new();
    let mut headings: Vec<(usize, u8)> = Vec::new();
    let mut blocks: Vec<(usize, usize)> = Vec::new();

    let mut in_fence: Option<(char, usize)> = None;
    let mut cur_block_start: Option<usize> = None;

    for (idx, raw_line) in body.lines().enumerate() {
        let line_no = fm_lines + idx + 1;
        let trimmed = raw_line.trim();

        let mut is_heading = false;
        let mut task_state = None;
        let was_in_fence = in_fence.is_some();

        if let Some((fc, flen)) = in_fence {
            if let Some((c, n)) = fence_marker(trimmed) {
                if c == fc && n >= flen && trimmed.chars().all(|ch| ch == fc) {
                    in_fence = None;
                }
            }
        } else if let Some(marker) = fence_marker(trimmed) {
            if let Some(bs) = cur_block_start.take() {
                blocks.push((bs, idx));
            }
            cur_block_start = Some(idx);
            in_fence = Some(marker);
        } else if let Some(level) = parse_atx_heading_level(raw_line) {
            is_heading = true;
            headings.push((idx, level));
        } else {
            task_state = parse_task_line_state(raw_line);
        }

        lines.push(DocLine {
            line_no,
            text: raw_line.to_string(),
            cell_index: None,
            cell_line: None,
            task_state,
        });

        // Update block spans
        if was_in_fence {
            if in_fence.is_none() {
                if let Some(bs) = cur_block_start.take() {
                    blocks.push((bs, idx + 1));
                }
            }
        } else if in_fence.is_none() {
            if trimmed.is_empty() {
                if let Some(bs) = cur_block_start.take() {
                    blocks.push((bs, idx));
                }
            } else if is_heading {
                if let Some(bs) = cur_block_start.take() {
                    blocks.push((bs, idx));
                }
                blocks.push((idx, idx + 1));
            } else if cur_block_start.is_none() {
                cur_block_start = Some(idx);
            }
        }
    }
    if let Some(bs) = cur_block_start.take() {
        blocks.push((bs, lines.len()));
    }

    // Build Obsidian-compatible heading sections: preamble (0..first_heading) + each heading
    // down to the next heading of any level (so an H1 note title never collapses the whole file
    // into a single section).
    let mut sections = Vec::new();
    let total = lines.len();
    if headings.is_empty() {
        if total > 0 {
            sections.push((0, total));
        }
    } else {
        if headings[0].0 > 0 {
            sections.push((0, headings[0].0));
        }
        for (hi, &(start_idx, _level)) in headings.iter().enumerate() {
            let end_idx = headings.get(hi + 1).map(|&(idx, _)| idx).unwrap_or(total);
            sections.push((start_idx, end_idx));
        }
    }

    ParsedSearchDoc {
        lines,
        blocks,
        sections,
    }
}

fn build_notebook_search_doc(raw: &str) -> ParsedSearchDoc {
    let mut lines = Vec::new();
    let mut blocks = Vec::new();
    let mut sections = Vec::new();
    for (ci, (cell_type, src, plain_out)) in notebook::extract_notebook_search_cells(raw).into_iter().enumerate() {
        let start = lines.len();
        let mut in_fence: Option<(char, usize)> = None;
        for (li, l) in src.lines().enumerate() {
            let mut task_state = None;
            if cell_type == "markdown" {
                let trimmed = l.trim();
                if let Some((fc, flen)) = in_fence {
                    if let Some((c, n)) = fence_marker(trimmed) {
                        if c == fc && n >= flen && trimmed.chars().all(|ch| ch == fc) {
                            in_fence = None;
                        }
                    }
                } else if let Some(marker) = fence_marker(trimmed) {
                    in_fence = Some(marker);
                } else {
                    task_state = parse_task_line_state(l);
                }
            }
            lines.push(DocLine {
                line_no: ci + 1,
                text: l.to_string(),
                cell_index: Some(ci),
                cell_line: Some(li + 1),
                task_state,
            });
        }
        for l in plain_out.lines() {
            if !l.trim().is_empty() {
                lines.push(DocLine {
                    line_no: ci + 1,
                    text: l.to_string(),
                    cell_index: Some(ci),
                    cell_line: None,
                    task_state: None,
                });
            }
        }
        let end = lines.len();
        if end > start {
            blocks.push((start, end));
            sections.push((start, end));
        }
    }
    ParsedSearchDoc {
        lines,
        blocks,
        sections,
    }
}

fn build_canvas_search_doc(raw: &str) -> ParsedSearchDoc {
    let canvas_lines = canvas::extract_canvas_search_lines(raw);
    let mut lines = Vec::with_capacity(canvas_lines.len());
    for (line_no, text) in canvas_lines {
        let task_state = parse_checkbox_line(&text);
        lines.push(DocLine {
            line_no,
            text,
            cell_index: None,
            cell_line: None,
            task_state,
        });
    }
    let total = lines.len();
    let blocks = if total > 0 { vec![(0, total)] } else { vec![] };
    let sections = blocks.clone();
    ParsedSearchDoc {
        lines,
        blocks,
        sections,
    }
}

fn build_html_search_doc(raw: &str) -> ParsedSearchDoc {
    let prose_lines = html::extract_html_prose_lines(raw);
    let mut lines = Vec::with_capacity(prose_lines.len());
    for (line_no, prose) in prose_lines {
        lines.push(DocLine {
            line_no,
            text: prose,
            cell_index: None,
            cell_line: None,
            task_state: None,
        });
    }
    let total = lines.len();
    let blocks = if total > 0 { vec![(0, total)] } else { vec![] };
    let sections = blocks.clone();
    ParsedSearchDoc {
        lines,
        blocks,
        sections,
    }
}

#[derive(Clone, Copy)]
enum EvalScope {
    WholeNote,
    Span(usize, usize),
    Line(usize),
}

struct EvalContext<'a> {
    rel_path: &'a str,
    note: &'a IndexedNote,
    doc: Option<&'a ParsedSearchDoc>,
    /// Collected matched line indices -> UTF-16 highlight ranges (positive branches only)
    hits: BTreeMap<usize, Vec<[usize; 2]>>,
}

impl<'a> EvalContext<'a> {
    fn eval(&mut self, expr: &QueryExpr, scope: EvalScope, collect: bool) -> bool {
        match expr {
            QueryExpr::And(xs) => {
                // Evaluate in a scratch buffer if collecting so failed branches don't pollute highlights
                let mut local = BTreeMap::new();
                for child in xs {
                    let mut sub = EvalContext {
                        rel_path: self.rel_path,
                        note: self.note,
                        doc: self.doc,
                        hits: BTreeMap::new(),
                    };
                    if !sub.eval(child, scope, collect) {
                        return false;
                    }
                    if collect {
                        merge_hits(&mut local, sub.hits);
                    }
                }
                if collect {
                    merge_hits(&mut self.hits, local);
                }
                true
            }
            QueryExpr::Or(xs) => {
                let mut matched_any = false;
                let mut local = BTreeMap::new();
                for child in xs {
                    let mut sub = EvalContext {
                        rel_path: self.rel_path,
                        note: self.note,
                        doc: self.doc,
                        hits: BTreeMap::new(),
                    };
                    if sub.eval(child, scope, collect) {
                        matched_any = true;
                        if collect {
                            merge_hits(&mut local, sub.hits);
                        } else {
                            return true;
                        }
                    }
                }
                if matched_any && collect {
                    merge_hits(&mut self.hits, local);
                }
                matched_any
            }
            QueryExpr::Not(inner) => !self.eval(inner, scope, false),
            QueryExpr::Term(term) => self.eval_term(term, scope, collect),
        }
    }

    fn eval_term(&mut self, term: &SearchTerm, scope: EvalScope, collect: bool) -> bool {
        match term {
            SearchTerm::Tag {
                tag,
                case_sensitive,
            } => matches_tag(&self.note.meta.tags, tag, *case_sensitive),
            SearchTerm::Path(m) => m.is_match(self.rel_path),
            SearchTerm::File(m) => matches_file(self.rel_path, &self.note.meta, m),
            SearchTerm::Prop { key, value } => matches_property(self.note, key, value.as_ref()),
            SearchTerm::Content(inner) => match scope {
                EvalScope::WholeNote => {
                    let total = self.doc.map(|d| d.lines.len()).unwrap_or(0);
                    self.eval(inner, EvalScope::Span(0, total), collect)
                }
                other => self.eval(inner, other, collect),
            },
            SearchTerm::Line(inner) => {
                let Some(doc) = self.doc else {
                    return false;
                };
                let (start, end) = match scope {
                    EvalScope::WholeNote => (0, doc.lines.len()),
                    EvalScope::Span(s, e) => (s, e),
                    EvalScope::Line(i) => (i, (i + 1).min(doc.lines.len())),
                };
                let mut matched = false;
                for li in start..end {
                    let mut sub = EvalContext {
                        rel_path: self.rel_path,
                        note: self.note,
                        doc: self.doc,
                        hits: BTreeMap::new(),
                    };
                    if sub.eval(inner, EvalScope::Line(li), collect) {
                        matched = true;
                        if collect {
                            if sub.hits.is_empty() {
                                self.hits.entry(li).or_default();
                            } else {
                                merge_hits(&mut self.hits, sub.hits);
                            }
                        } else {
                            return true;
                        }
                    }
                }
                matched
            }
            SearchTerm::Block(inner) => {
                let Some(doc) = self.doc else {
                    return false;
                };
                let mut matched = false;
                for &(bs, be) in &doc.blocks {
                    if let EvalScope::Span(s, e) = scope {
                        if be <= s || bs >= e {
                            continue;
                        }
                    } else if let EvalScope::Line(li) = scope {
                        if li < bs || li >= be {
                            continue;
                        }
                    }
                    let mut sub = EvalContext {
                        rel_path: self.rel_path,
                        note: self.note,
                        doc: self.doc,
                        hits: BTreeMap::new(),
                    };
                    if sub.eval(inner, EvalScope::Span(bs, be), collect) {
                        matched = true;
                        if collect {
                            merge_hits(&mut self.hits, sub.hits);
                        } else {
                            return true;
                        }
                    }
                }
                matched
            }
            SearchTerm::Section(inner) => {
                let Some(doc) = self.doc else {
                    return false;
                };
                let mut matched = false;
                for &(ss, se) in &doc.sections {
                    if let EvalScope::Span(s, e) = scope {
                        if se <= s || ss >= e {
                            continue;
                        }
                    } else if let EvalScope::Line(li) = scope {
                        if li < ss || li >= se {
                            continue;
                        }
                    }
                    let mut sub = EvalContext {
                        rel_path: self.rel_path,
                        note: self.note,
                        doc: self.doc,
                        hits: BTreeMap::new(),
                    };
                    if sub.eval(inner, EvalScope::Span(ss, se), collect) {
                        matched = true;
                        if collect {
                            merge_hits(&mut self.hits, sub.hits);
                        } else {
                            return true;
                        }
                    }
                }
                matched
            }
            SearchTerm::Task { filter, expr } => {
                let Some(doc) = self.doc else {
                    return false;
                };
                let (start, end) = match scope {
                    EvalScope::WholeNote => (0, doc.lines.len()),
                    EvalScope::Span(s, e) => (s, e),
                    EvalScope::Line(i) => (i, (i + 1).min(doc.lines.len())),
                };
                let mut matched = false;
                for li in start..end {
                    let Some(checked) = doc.lines[li].task_state else {
                        continue;
                    };
                    let state_ok = match filter {
                        TaskFilter::Any => true,
                        TaskFilter::Todo => !checked,
                        TaskFilter::Done => checked,
                    };
                    if !state_ok {
                        continue;
                    }
                    match expr {
                        None => {
                            matched = true;
                            if collect {
                                self.hits.entry(li).or_default();
                            } else {
                                return true;
                            }
                        }
                        Some(sub_expr) => {
                            let mut sub = EvalContext {
                                rel_path: self.rel_path,
                                note: self.note,
                                doc: self.doc,
                                hits: BTreeMap::new(),
                            };
                            if sub.eval(sub_expr, EvalScope::Line(li), collect) {
                                matched = true;
                                if collect {
                                    if sub.hits.is_empty() {
                                        self.hits.entry(li).or_default();
                                    } else {
                                        merge_hits(&mut self.hits, sub.hits);
                                    }
                                } else {
                                    return true;
                                }
                            }
                        }
                    }
                }
                matched
            }
            SearchTerm::Text(matcher) => match scope {
                EvalScope::Line(li) => {
                    let Some(doc) = self.doc else {
                        return false;
                    };
                    let Some(line) = doc.lines.get(li) else {
                        return false;
                    };
                    if matcher.is_match(&line.text) {
                        if collect {
                            let entry = self.hits.entry(li).or_default();
                            matcher.find_utf16_ranges(&line.text, entry);
                        }
                        true
                    } else {
                        false
                    }
                }
                EvalScope::Span(start, end) => {
                    let Some(doc) = self.doc else {
                        return false;
                    };
                    let mut matched = false;
                    for li in start..end.min(doc.lines.len()) {
                        let line = &doc.lines[li];
                        if matcher.is_match(&line.text) {
                            matched = true;
                            if collect {
                                let entry = self.hits.entry(li).or_default();
                                matcher.find_utf16_ranges(&line.text, entry);
                            } else {
                                return true;
                            }
                        }
                    }
                    matched
                }
                EvalScope::WholeNote => {
                    let mut matched = false;
                    if matcher.is_match(&self.note.meta.title)
                        || matcher.is_match(self.rel_path)
                        || self.note.meta.aliases.iter().any(|a| matcher.is_match(a))
                        || self
                            .note
                            .meta
                            .project
                            .as_ref()
                            .is_some_and(|p| matcher.is_match(p))
                        || self
                            .note
                            .meta
                            .tags
                            .iter()
                            .any(|t| matcher.is_match(t) || matcher.is_match(&format!("#{t}")))
                    {
                        matched = true;
                    }
                    if let Some(doc) = self.doc {
                        for (li, line) in doc.lines.iter().enumerate() {
                            if matcher.is_match(&line.text) {
                                matched = true;
                                if collect {
                                    let entry = self.hits.entry(li).or_default();
                                    matcher.find_utf16_ranges(&line.text, entry);
                                } else if !collect {
                                    return true;
                                }
                            }
                        }
                    }
                    matched
                }
            },
        }
    }
}

fn merge_hits(dst: &mut BTreeMap<usize, Vec<[usize; 2]>>, src: BTreeMap<usize, Vec<[usize; 2]>>) {
    for (line_idx, ranges) in src {
        dst.entry(line_idx).or_default().extend(ranges);
    }
}

fn normalize_ranges(ranges: &mut Vec<[usize; 2]>, max_u16: usize) {
    ranges.retain(|r| r[1] > r[0] && r[0] < max_u16);
    for r in ranges.iter_mut() {
        r[1] = r[1].min(max_u16);
    }
    ranges.sort_by_key(|r| (r[0], r[1]));
    let mut merged: Vec<[usize; 2]> = Vec::with_capacity(ranges.len());
    for r in ranges.drain(..) {
        if let Some(last) = merged.last_mut() {
            if r[0] <= last[1] {
                last[1] = last[1].max(r[1]);
                continue;
            }
        }
        merged.push(r);
    }
    *ranges = merged;
}

/// Trim a long line cleanly into a display snippet centered around the first match, remapping UTF-16 ranges.
fn clip_line_with_ranges(raw_line: &str, ranges: &[[usize; 2]]) -> (String, Vec<[usize; 2]>) {
    let trimmed_start_bytes = raw_line.len() - raw_line.trim_start().len();
    let trimmed = raw_line.trim();
    let lead_u16 = byte_to_utf16(raw_line, trimmed_start_bytes);
    let trimmed_u16_len = trimmed.encode_utf16().count();

    let mut shifted: Vec<[usize; 2]> = ranges
        .iter()
        .filter_map(|&[s, e]| {
            let ns = s.saturating_sub(lead_u16);
            let ne = e.saturating_sub(lead_u16).min(trimmed_u16_len);
            (ne > ns).then_some([ns, ne])
        })
        .collect();
    normalize_ranges(&mut shifted, trimmed_u16_len);

    if trimmed.chars().count() <= MAX_LINE_DISPLAY_CHARS {
        return (trimmed.to_string(), shifted);
    }

    // Center window around first match if present
    let focus_u16 = shifted.first().map(|r| r[0]).unwrap_or(0);
    let chars: Vec<(usize, char)> = trimmed.char_indices().collect();
    // Map focus UTF-16 index to char index
    let mut acc_u16 = 0usize;
    let mut focus_ci = 0usize;
    for (ci, &(_, ch)) in chars.iter().enumerate() {
        if acc_u16 >= focus_u16 {
            focus_ci = ci;
            break;
        }
        acc_u16 += ch.len_utf16();
        focus_ci = ci;
    }
    let start_ci = focus_ci.saturating_sub(48);
    let end_ci = (start_ci + MAX_LINE_DISPLAY_CHARS).min(chars.len());
    let start_b = chars.get(start_ci).map(|&(b, _)| b).unwrap_or(0);
    let end_b = chars
        .get(end_ci)
        .map(|&(b, _)| b)
        .unwrap_or(trimmed.len());
    let prefix = if start_ci > 0 { "…" } else { "" };
    let suffix = if end_ci < chars.len() { "…" } else { "" };
    let prefix_u16 = prefix.encode_utf16().count();
    let slice_start_u16 = byte_to_utf16(trimmed, start_b);
    let slice_end_u16 = byte_to_utf16(trimmed, end_b);

    let out_text = format!("{prefix}{}{suffix}", &trimmed[start_b..end_b]);
    let out_u16_len = out_text.encode_utf16().count();
    let mut out_ranges: Vec<[usize; 2]> = shifted
        .into_iter()
        .filter_map(|[s, e]| {
            if e <= slice_start_u16 || s >= slice_end_u16 {
                return None;
            }
            let ns = s.saturating_sub(slice_start_u16) + prefix_u16;
            let ne = (e.min(slice_end_u16) - slice_start_u16) + prefix_u16;
            (ne > ns).then_some([ns, ne])
        })
        .collect();
    normalize_ranges(&mut out_ranges, out_u16_len);
    (out_text, out_ranges)
}

fn collect_positive_literals(expr: &QueryExpr, out: &mut Vec<String>) {
    match expr {
        QueryExpr::Not(_) => {}
        QueryExpr::And(xs) | QueryExpr::Or(xs) => {
            for c in xs {
                collect_positive_literals(c, out);
            }
        }
        QueryExpr::Term(term) => match term {
            SearchTerm::Text(m) | SearchTerm::File(m) | SearchTerm::Path(m) => {
                if let Some(s) = m.literal_str() {
                    if !s.is_empty() {
                        out.push(nfc_lower(s));
                    }
                }
            }
            SearchTerm::Tag { tag, .. } => {
                if !tag.is_empty() {
                    out.push(nfc_lower(tag));
                }
            }
            SearchTerm::Content(inner)
            | SearchTerm::Line(inner)
            | SearchTerm::Block(inner)
            | SearchTerm::Section(inner) => collect_positive_literals(inner, out),
            SearchTerm::Task {
                expr: Some(inner), ..
            } => collect_positive_literals(inner, out),
            _ => {}
        },
    }
}

fn score_note(
    rel_path: &str,
    note: &IndexedNote,
    literals_low: &[String],
    bm25_bonus: f64,
    line_hit_count: usize,
) -> i64 {
    let mut score: i64 = 10;
    let path_low = nfc_lower(rel_path);
    for lit in literals_low {
        if note.title_lower == *lit {
            score += 120;
        } else if note.title_lower.contains(lit.as_str()) {
            score += 70;
        }
        if note.aliases_lower.iter().any(|a| a == lit) {
            score += 95;
        } else if note.aliases_lower.iter().any(|a| a.contains(lit.as_str())) {
            score += 55;
        }
        if path_low.contains(lit.as_str()) {
            score += 35;
        }
        if note.meta.tags.iter().any(|t| nfc_lower(t).contains(lit.as_str())) {
            score += 40;
        }
    }
    score += (bm25_bonus.min(30.0)) as i64;
    score += (line_hit_count.min(20) * 2) as i64;
    score
}

/// Execute a full two-stage Obsidian Search Pro query across a single vault.
pub fn execute_vault_search(
    vault: &VaultConfig,
    idx: &VaultIndex,
    search_db: &SearchDb,
    sessions_by_path: &HashMap<String, Vec<NoteSessionLink>>,
    expr: &QueryExpr,
    opts: &SearchOptions,
) -> SearchResponse {
    let needs_body = expr_needs_disk_body(expr);
    let mut literals_low = Vec::new();
    collect_positive_literals(expr, &mut literals_low);

    // Stage 1: Narrow candidate note paths via FTS5 (when indexable) or in-memory VaultIndex
    let mut fts_scores: HashMap<String, f64> = HashMap::new();
    let fts_expr = if needs_body {
        build_fts_prefilter(expr)
    } else {
        None
    };

    let candidate_paths: Vec<String> = if let Some(ref fts_q) = fts_expr {
        match search_db.fts_candidates(&vault.id, fts_q, None) {
            Ok(rows) => {
                let mut seen = HashSet::new();
                let mut cands = Vec::new();
                for (p, rel_score) in rows {
                    if idx.notes.contains_key(&p) && seen.insert(p.clone()) {
                        fts_scores.insert(p.clone(), rel_score);
                        cands.push(p);
                    }
                }
                // Defensively include notes whose indexed body was truncated (e.g. >256 KiB md or >64 KiB ipynb)
                for (p, note) in &idx.notes {
                    if (is_indexed_body_truncated(note) || note.raw_len as usize > MAX_FTS_INDEXED_BYTES)
                        && seen.insert(p.clone())
                    {
                        cands.push(p.clone());
                    }
                }
                cands
            }
            Err(_) => {
                // Sound fallback to full VaultIndex scan if FTS5 query execution fails
                idx.notes.keys().cloned().collect()
            }
        }
    } else {
        idx.notes.keys().cloned().collect()
    };

    // Stage 2: Metadata pruning + on-demand original-case disk verification & line-match extraction
    let mut hits = Vec::new();
    let mut total_matches = 0usize;

    for rel_path in candidate_paths {
        let Some(note) = idx.notes.get(&rel_path) else {
            continue;
        };
        if prefilter_metadata(expr, &rel_path, note) == Some(false) {
            continue;
        }

        let parsed_doc = if needs_body {
            let Ok(abs) = resolve_in_vault(std::path::Path::new(&vault.root_path), &rel_path, false) else {
                continue;
            };
            let Ok(meta) = std::fs::metadata(&abs) else {
                continue;
            };
            let max_bytes = crate::vault::max_bytes_for_note_path(&rel_path) as u64;
            if meta.len() > max_bytes {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&abs) else {
                continue;
            };
            if notebook::is_notebook_path(&rel_path) {
                Some(build_notebook_search_doc(&raw))
            } else if html::is_html_path(&rel_path) {
                Some(build_html_search_doc(&raw))
            } else if canvas::is_canvas_path(&rel_path) {
                Some(build_canvas_search_doc(&raw))
            } else {
                Some(build_markdown_search_doc(&raw))
            }
        } else {
            None
        };

        let mut ctx = EvalContext {
            rel_path: &rel_path,
            note,
            doc: parsed_doc.as_ref(),
            hits: BTreeMap::new(),
        };
        if !ctx.eval(expr, EvalScope::WholeNote, true) {
            continue;
        }

        let line_hit_count = ctx.hits.len();
        total_matches += line_hit_count.max(1);

        let mut matches = Vec::new();
        if let Some(ref doc) = parsed_doc {
            for (line_idx, ranges) in ctx.hits.iter().take(MAX_LINE_MATCHES_PER_NOTE) {
                if let Some(dl) = doc.lines.get(*line_idx) {
                    let (text, norm_ranges) = clip_line_with_ranges(&dl.text, ranges);
                    matches.push(SearchLineMatch {
                        line: dl.line_no,
                        text,
                        ranges: norm_ranges,
                        cell_index: dl.cell_index,
                        cell_line: dl.cell_line,
                        page: None,
                    });
                }
            }
        }

        let snippet = matches
            .first()
            .map(|m| m.text.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| note.meta.excerpt.clone());

        let mut meta = note.meta.clone();
        if let Some(links) = sessions_by_path.get(&rel_path) {
            meta.sessions = links.clone();
        }
        let bm25_bonus = fts_scores.get(&rel_path).copied().unwrap_or(0.0);
        let score = score_note(&rel_path, note, &literals_low, bm25_bonus, line_hit_count);

        hits.push(SearchHit {
            meta,
            score,
            snippet,
            matches,
            match_count: line_hit_count,
        });
    }

    // Also search indexed PDF pages in `notes-search.db` when the query can match PDF text/path/file
    if !expr_requires_markdown_only_meta(expr) {
        let pdf_rows = search_db
            .query_pdf_pages(&vault.id, fts_expr.as_deref(), None)
            .unwrap_or_default();
        let mut by_pdf: BTreeMap<String, (String, Vec<SearchLineMatch>)> = BTreeMap::new();
        let mut live_pdf_cache: HashMap<String, bool> = HashMap::new();
        let mut dead_pdfs: Vec<String> = Vec::new();
        let vault_root = std::path::Path::new(&vault.root_path);
        for row in pdf_rows {
            let exists = *live_pdf_cache.entry(row.rel_path.clone()).or_insert_with(|| {
                let ok = resolve_in_vault(vault_root, &row.rel_path, false)
                    .is_ok_and(|abs| abs.is_file());
                if !ok {
                    dead_pdfs.push(row.rel_path.clone());
                }
                ok
            });
            if !exists {
                continue;
            }
            let synth_meta = synthesize_pdf_meta(&vault.id, &row.rel_path, &row.etag);
            let synth_note = IndexedNote {
                meta: synth_meta,
                properties: serde_json::Map::new(),
                outline: vec![],
                blocks: vec![],
                outlinks: vec![],
                outlink_contexts: vec![],
                external_links: vec![],
                attachments: vec![],
                frontmatter_lines: 0,
                body_lower: nfc_lower(&row.text),
                title_lower: nfc_lower(row.rel_path.rsplit('/').next().unwrap_or(&row.rel_path)),
                aliases_lower: vec![],
                raw_len: row.text.len() as u64,
                mtime_ms: 0,
            };
            let page_doc = ParsedSearchDoc {
                lines: row
                    .text
                    .lines()
                    .map(|l| DocLine {
                        line_no: row.page_num,
                        text: l.to_string(),
                        cell_index: None,
                        cell_line: None,
                        task_state: None,
                    })
                    .collect(),
                blocks: vec![(0, row.text.lines().count())],
                sections: vec![(0, row.text.lines().count())],
            };
            let mut ctx = EvalContext {
                rel_path: &row.rel_path,
                note: &synth_note,
                doc: Some(&page_doc),
                hits: BTreeMap::new(),
            };
            if !ctx.eval(expr, EvalScope::WholeNote, true) {
                continue;
            }
            let entry = by_pdf
                .entry(row.rel_path.clone())
                .or_insert_with(|| (row.etag.clone(), Vec::new()));
            if let Some((first_li, ranges)) = ctx.hits.iter().next() {
                if let Some(dl) = page_doc.lines.get(*first_li) {
                    let (text, norm_ranges) = clip_line_with_ranges(&dl.text, ranges);
                    if entry.1.len() < MAX_LINE_MATCHES_PER_NOTE {
                        entry.1.push(SearchLineMatch {
                            line: row.page_num,
                            text,
                            ranges: norm_ranges,
                            cell_index: None,
                            cell_line: None,
                            page: Some(row.page_num),
                        });
                    }
                }
            }
        }
        for missing in dead_pdfs {
            let _ = search_db.remove_pdf_pages(&vault.id, &missing);
        }
        for (rel_path, (etag, matches)) in by_pdf {
            let count = matches.len();
            total_matches += count.max(1);
            let snippet = matches
                .first()
                .map(|m| m.text.clone())
                .unwrap_or_default();
            let meta = synthesize_pdf_meta(&vault.id, &rel_path, &etag);
            hits.push(SearchHit {
                meta,
                score: 25 + (count.min(10) as i64 * 2),
                snippet,
                matches,
                match_count: count,
            });
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(b.meta.updated_at.cmp(&a.meta.updated_at))
            .then(a.meta.path.cmp(&b.meta.path))
    });
    let total_notes = hits.len();
    hits.truncate(opts.limit.max(1));
    SearchResponse {
        hits,
        total_notes,
        total_matches,
    }
}

fn expr_requires_markdown_only_meta(expr: &QueryExpr) -> bool {
    match expr {
        QueryExpr::And(xs) => xs.iter().any(expr_requires_markdown_only_meta),
        QueryExpr::Or(xs) => !xs.is_empty() && xs.iter().all(expr_requires_markdown_only_meta),
        QueryExpr::Not(_) => false,
        QueryExpr::Term(term) => matches!(
            term,
            SearchTerm::Tag { .. } | SearchTerm::Prop { .. } | SearchTerm::Task { .. }
        ),
    }
}

fn synthesize_pdf_meta(vault_id: &str, rel_path: &str, etag: &str) -> NoteMeta {
    let folder = rel_path
        .rsplit_once('/')
        .map(|(f, _)| f.to_string())
        .unwrap_or_default();
    let title = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .to_string();
    NoteMeta {
        vault_id: vault_id.to_string(),
        path: rel_path.to_string(),
        folder,
        title,
        excerpt: String::new(),
        status: None,
        priority: None,
        project: None,
        due: None,
        pinned: false,
        tags: vec![],
        aliases: vec![],
        checks_done: 0,
        checks_total: 0,
        created_at: 0,
        updated_at: 0,
        size_bytes: 0,
        etag: etag.to_string(),
        sessions: vec![],
        in_trash: false,
        doc_kind: "pdf".into(),
        cell_count: None,
        kernel_lang: None,
        artifact_type: None,
    }
}
