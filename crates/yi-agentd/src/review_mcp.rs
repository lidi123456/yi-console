//! Read-only code review MCP gateway (`yi_review`).
//!
//! Provides read-only review scope and unified diff access to AI review side chats
//! across all 7 structured providers, while native read/grep/glob and shell commands run
//! directly via the provider's own tools.
//!
//! Security boundary:
//! - Strictly read-only (`review_scope`, `review_diff`).
//! - Local IPC only (`review.mcp`), bound to the first proxy PID + parent AI tool (`proxy_access`).
//! - Paths are strictly repo-relative; absolute paths and `..` are rejected.
//! - Every git command runs via `gitops` (`GIT_OPTIONAL_LOCKS=0`).

use crate::computer_use::{process, proxy_access, ProxyAccess};
use crate::mcp::{run_stdio_proxy, tool_error, tool_ok, write_ticket_file, StdioProxyConfig};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use yi_proto::{error_codes, AppError, ReviewMeta, SessionInfo};

pub const SERVER: &str = "yi_review";
pub const TOOLS: &[&str] = &["review_scope", "review_diff"];

const DEFAULT_DIFF_CHARS: usize = 24_000;
const MAX_DIFF_CHARS: usize = 48_000;
const MAX_SCOPE_CHARS: usize = 24_000;
const DEFAULT_SCOPE_LIMIT: usize = 200;
const MAX_SCOPE_LIMIT: usize = 500;
const DEFAULT_DIFF_FILES: usize = 20;
const MAX_DIFF_FILES: usize = 100;

const GUIDE: &str = "The yi_review tools provide strictly read-only, pre-authorized access to the user-filtered \
review scope (`review_scope`) and unified diffs (`review_diff`). \
To read repository files, search code, or inspect git objects/history, use your own native read/grep/glob tools \
or read-only shell commands (`rg`, `git diff`, `git show`, `git status`), which are already pre-authorized without prompts; \
never attempt to modify files or git state.";

pub fn tool_names() -> impl Iterator<Item = &'static str> {
    TOOLS.iter().copied()
}

struct ReviewGrant {
    ticket: String,
    proxy: Option<(u32, Option<u32>)>,
}

pub struct ReviewMcp {
    tickets_dir: PathBuf,
    grants: Mutex<HashMap<String, ReviewGrant>>,
}

impl Default for ReviewMcp {
    fn default() -> Self {
        Self::new(crate::paths::base_dir().join("review-mcp-tickets"))
    }
}

impl ReviewMcp {
    pub fn new(tickets_dir: PathBuf) -> Self {
        Self {
            tickets_dir,
            grants: Mutex::new(HashMap::new()),
        }
    }

    fn ticket_path(&self, sid: &str) -> PathBuf {
        self.tickets_dir.join(format!("{sid}.json"))
    }

    #[allow(dead_code)]
    pub fn ensure_session(&self, sid: &str) -> Result<()> {
        if !crate::hub::is_safe_ticket_sid(sid) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.invalidId",
                "Invalid session ID",
            )
            .into());
        }
        let path = self.ticket_path(sid);
        let mut grants = self.grants.lock().unwrap();
        if let Some(g) = grants.get(sid) {
            if path.is_file() {
                return Ok(());
            }
            write_ticket_file(&path, &g.ticket)?;
            return Ok(());
        }
        let ticket = uuid::Uuid::new_v4().to_string();
        write_ticket_file(&path, &ticket)?;
        grants.insert(sid.to_string(), ReviewGrant { ticket, proxy: None });
        Ok(())
    }

    pub fn release_proxy(&self, sid: &str) {
        if let Some(g) = self.grants.lock().unwrap().get_mut(sid) {
            g.proxy = None;
        }
    }

    pub fn remove_session(&self, sid: &str) {
        if !crate::hub::is_safe_ticket_sid(sid) {
            return;
        }
        if self.grants.lock().unwrap().remove(sid).is_some() {
            let _ = std::fs::remove_file(self.ticket_path(sid));
        }
    }

    #[allow(dead_code)]
    pub fn mcp_config(&self, sid: &str) -> Option<Value> {
        self.grants.lock().unwrap().get(sid)?;
        Some(json!({
            "command": std::env::current_exe().ok()?.to_string_lossy(),
            "args": proxy_args(std::env::var_os("YI_CONSOLE_HOME"), sid, &self.ticket_path(sid)),
        }))
    }

    pub fn authorizes(&self, sid: &str, name: &str) -> bool {
        let Some(tool) = name.strip_prefix("mcp__yi_review__") else {
            return false;
        };
        tool_names().any(|t| t == tool) && self.grants.lock().unwrap().contains_key(sid)
    }

    pub async fn proxy_call(
        &self,
        hub: &Arc<crate::hub::Hub>,
        sid: &str,
        ticket: &str,
        packet: Value,
        pid: Option<u32>,
    ) -> Result<Value> {
        let pid = pid.ok_or_else(|| {
            AppError::unauthorized(
                "review.proxyPidUnknown",
                "Unable to verify code review proxy process",
            )
        })?;
        {
            let mut grants = self.grants.lock().unwrap();
            let g = grants.get_mut(sid).ok_or_else(|| {
                AppError::forbidden(
                    "review.mcpNotEnabled",
                    "Read-only code review tools are not enabled for this session",
                )
            })?;
            if g.ticket != ticket {
                return Err(AppError::unauthorized(
                    "review.ticketInvalid",
                    "Code review proxy ticket is no longer valid; restart the review",
                )
                .into());
            }
            let parent = process::parent(pid);
            match proxy_access(g.proxy, pid, parent, process::alive) {
                ProxyAccess::Deny => {
                    return Err(AppError::forbidden(
                        "review.proxyDenied",
                        "yi_review only accepts the proxy started by the AI tool itself; call yi_review tools directly",
                    )
                    .into());
                }
                ProxyAccess::Bind => g.proxy = Some((pid, parent)),
                ProxyAccess::Allow => {}
            }
        }
        // Diff and scope queries run blocking git subprocesses and disk I/O; keep them off tokio workers.
        let (hub, sid, ticket) = (hub.clone(), sid.to_string(), ticket.to_string());
        tokio::task::spawn_blocking(move || hub.review_mcp.mcp(&hub, &sid, &ticket, packet)).await?
    }

    pub fn mcp(
        &self,
        hub: &crate::hub::Hub,
        sid: &str,
        ticket: &str,
        packet: Value,
    ) -> Result<Value> {
        {
            let grants = self.grants.lock().unwrap();
            let g = grants.get(sid).ok_or_else(|| {
                AppError::forbidden(
                    "review.mcpNotEnabled",
                    "Read-only code review tools are not enabled for this session",
                )
            })?;
            if g.ticket != ticket {
                return Err(AppError::unauthorized(
                    "review.ticketInvalid",
                    "Code review proxy ticket is no longer valid; restart the review",
                )
                .into());
            }
        }
        let params = &packet["params"];
        match packet["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "serverInfo": {"name": SERVER, "version": yi_proto::DAEMON_VERSION},
                "capabilities": {"tools": {}},
                "instructions": GUIDE,
            })),
            "tools/list" => Ok(json!({"tools": tool_schemas()})),
            "ping" => Ok(json!({})),
            "resources/list" => Ok(json!({"resources": []})),
            "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
            "prompts/list" => Ok(json!({"prompts": []})),
            "tools/call" => self.tool_call(hub, sid, params),
            m => bail!("Unsupported yi_review MCP request: {m}"),
        }
    }

    fn tool_call(&self, hub: &crate::hub::Hub, caller_sid: &str, params: &Value) -> Result<Value> {
        let tool = params["name"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing tool name"))?;
        if !tool_names().any(|t| t == tool) {
            bail!("Unknown code review tool: {tool}");
        }
        let mut args = params["arguments"].as_object().cloned().unwrap_or_default();
        args.remove("__tool_use_purpose");
        args.remove("toolSummary");
        let args = Value::Object(args);

        let Ok(caller) = hub.info(caller_sid) else {
            return Ok(tool_error("Current session does not exist"));
        };
        Ok(call_with_session(&caller, tool, &args))
    }
}

pub(crate) fn call_with_session(caller: &SessionInfo, tool: &str, args: &Value) -> Value {
    match tool {
        "review_scope" => call_scope(caller, args),
        "review_diff" => call_diff(caller, args),
        _ => tool_error(&format!("Unknown code review tool: {tool}")),
    }
}

fn norm_rel(p: &str) -> String {
    let mut s = p.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s.trim_end_matches('/').to_string()
}

fn validate_rel_path(raw: &str) -> Result<String> {
    let clean = norm_rel(raw);
    if clean.is_empty() || clean.contains('\0') {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "review.emptyFilePath",
            "File path cannot be empty",
        )
        .into());
    }
    if clean.starts_with('-') || Path::new(&clean).is_absolute() || Path::new(raw.trim()).is_absolute() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "review.repoRelativePathOnly",
            format!("Only repository-relative paths are allowed: {raw}"),
        )
        .param("path", raw)
        .into());
    }
    if clean.split('/').any(|c| c == ".." || c == ".") {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "review.invalidPathComponent",
            format!("Path cannot contain '..' or '.': {raw}"),
        )
        .param("path", raw)
        .into());
    }
    crate::gitops::check_paths(&[clean.clone()])?;
    Ok(clean)
}

fn scope_params_from_meta(meta: Option<&ReviewMeta>, with_diff: bool, paths: Option<&[String]>) -> Value {
    let mut obj = serde_json::Map::new();
    let mode = meta
        .map(|m| m.scope.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("uncommitted");
    obj.insert("mode".into(), json!(mode));
    obj.insert("diff".into(), json!(with_diff));
    if let Some(m) = meta {
        if let Some(f) = &m.uncommitted_filter {
            obj.insert("uncommittedFilter".into(), json!(f));
        }
        if let Some(b) = &m.base {
            obj.insert("base".into(), json!(b));
        }
        if let Some(t) = &m.target {
            obj.insert("target".into(), json!(t));
        }
        if let Some(inc) = m.include_uncommitted {
            obj.insert("includeUncommitted".into(), json!(inc));
        }
        if !m.commits.is_empty() {
            obj.insert("commits".into(), json!(m.commits));
        }
        if let Some(r) = &m.range_expr {
            obj.insert("range".into(), json!(r));
        }
    }
    if let Some(p) = paths {
        obj.insert("paths".into(), json!(p));
    }
    Value::Object(obj)
}

fn filter_scope_files(files: &[Value], meta: Option<&ReviewMeta>) -> Vec<Value> {
    let excluded: HashSet<&str> = meta
        .map(|m| m.excluded_files.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let included: HashSet<&str> = meta
        .map(|m| m.included_files.iter().map(String::as_str).collect())
        .unwrap_or_default();
    files
        .iter()
        .filter(|f| {
            let Some(p) = f["path"].as_str() else { return false };
            if excluded.contains(p) {
                return false;
            }
            if !included.is_empty() && !included.contains(p) {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

fn call_scope(caller: &SessionInfo, args: &Value) -> Value {
    let meta = caller.review.as_ref();
    let path_prefix = match args["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match validate_rel_path(raw) {
            Ok(p) => Some(p),
            Err(e) => return tool_error(&e.to_string()),
        },
        None => None,
    };
    let glob_re = match args["glob"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match crate::fsapi::glob_set(raw) {
            Ok(re) => re,
            Err(e) => return tool_error(&e.to_string()),
        },
        None => None,
    };
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let limit = args["limit"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, MAX_SCOPE_LIMIT))
        .unwrap_or(DEFAULT_SCOPE_LIMIT);

    let params = scope_params_from_meta(meta, false, None);
    let res = match crate::gitops::review_scope(&caller.cwd, &params) {
        Ok(r) => r,
        Err(e) => return tool_error(&format!("Failed to get review scope: {e}")),
    };
    if let Some(err) = res["error"].as_str() {
        return tool_error(err);
    }
    let mut files = filter_scope_files(res["files"].as_array().map(Vec::as_slice).unwrap_or(&[]), meta);
    if let Some(prefix) = path_prefix.as_deref() {
        let slash_prefix = format!("{prefix}/");
        files.retain(|f| {
            f["path"]
                .as_str()
                .is_some_and(|p| p == prefix || p.starts_with(&slash_prefix))
        });
    }
    if let Some(re) = glob_re.as_ref() {
        files.retain(|f| f["path"].as_str().is_some_and(|p| re.is_match(p)));
    }
    let total_files = files.len();

    let label = meta
        .and_then(|m| m.scope_label.as_deref())
        .unwrap_or_else(|| res["mode"].as_str().unwrap_or("uncommitted"));

    let mut out = format!(
        "Review scope: {label} (mode={}, branch={}, files={total_files})\n",
        res["mode"].as_str().unwrap_or("uncommitted"),
        res["branch"].as_str().unwrap_or(""),
    );
    if let (Some(b), Some(e)) = (res["baseRev"].as_str(), res["endRev"].as_str()) {
        out.push_str(&format!("Revisions: {b}..{e}\n"));
    }
    if let Some(m) = meta {
        if !m.excluded_files.is_empty() {
            out.push_str(&format!("Excluded files count: {} (do not review excluded files)\n", m.excluded_files.len()));
        }
    }
    out.push('\n');

    let mut out_chars = out.chars().count();
    let mut page_files = Vec::new();
    for f in files.iter().skip(offset).take(limit) {
        let path = f["path"].as_str().unwrap_or("");
        let display_path = match f["oldPath"].as_str() {
            Some(old) if !old.is_empty() => format!("{old} -> {path}"),
            _ => path.to_string(),
        };
        let st = f["status"].as_str().unwrap_or("M");
        let add = f["added"].as_u64();
        let del = f["deleted"].as_u64();
        let bin = f["binary"].as_bool().unwrap_or(false);
        let stat = if bin {
            "[binary]".to_string()
        } else {
            match (add, del) {
                (Some(a), Some(d)) => format!("+{a} -{d}"),
                (Some(a), None) => format!("+{a}"),
                (None, Some(d)) => format!("-{d}"),
                _ => String::new(),
            }
        };
        let line = if stat.is_empty() {
            format!("- [{st}] {display_path}\n")
        } else {
            format!("- [{st}] {display_path} ({stat})\n")
        };
        let line_chars = line.chars().count();
        if !page_files.is_empty() && out_chars + line_chars > MAX_SCOPE_CHARS - 160 {
            break;
        }
        out.push_str(&line);
        out_chars += line_chars;
        page_files.push(f.clone());
    }
    let returned = page_files.len();
    let truncated = offset.saturating_add(returned) < total_files;
    let next_offset = truncated.then(|| offset + returned);
    if total_files == 0 {
        out.push_str("(no matching files in review scope)\n");
    } else if offset >= total_files {
        out.push_str(&format!("(offset={offset} is past totalFiles={total_files})\n"));
    }
    if let Some(next) = next_offset {
        let remaining = total_files - (offset + returned);
        let mut hint_obj = serde_json::Map::new();
        if let Some(p) = path_prefix.as_deref() {
            hint_obj.insert("path".into(), json!(p));
        }
        if let Some(g) = args["glob"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            hint_obj.insert("glob".into(), json!(g));
        }
        hint_obj.insert("offset".into(), json!(next));
        if limit != DEFAULT_SCOPE_LIMIT {
            hint_obj.insert("limit".into(), json!(limit));
        }
        out.push_str(&format!(
            "\n... ({remaining} more files; call review_scope({}) or filter with path/glob)\n",
            Value::Object(hint_obj)
        ));
    }

    tool_ok(
        &out,
        json!({
            "scopeLabel": label,
            "mode": res["mode"],
            "branch": res["branch"],
            "baseRev": res["baseRev"],
            "endRev": res["endRev"],
            "totalFiles": total_files,
            "offset": offset,
            "returned": returned,
            "truncated": truncated,
            "nextOffset": next_offset,
            "files": page_files,
        }),
    )
}

fn call_diff(caller: &SessionInfo, args: &Value) -> Value {
    let meta = caller.review.as_ref();
    let mut explicit_paths: Vec<String> = Vec::new();
    let mut seen_explicit: HashSet<String> = HashSet::new();
    if let Some(raw) = args["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let p = match validate_rel_path(raw) {
            Ok(p) => p,
            Err(e) => return tool_error(&e.to_string()),
        };
        if seen_explicit.insert(p.clone()) {
            explicit_paths.push(p);
        }
    }
    let has_paths_array = args.get("paths").is_some_and(|v| !v.is_null());
    if let Some(arr) = args["paths"].as_array() {
        for item in arr {
            let Some(raw) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return tool_error("`paths` array must only contain non-empty relative path strings");
            };
            let p = match validate_rel_path(raw) {
                Ok(p) => p,
                Err(e) => return tool_error(&e.to_string()),
            };
            if seen_explicit.insert(p.clone()) {
                explicit_paths.push(p);
                if explicit_paths.len() > MAX_DIFF_FILES {
                    return tool_error(&format!(
                        "At most {MAX_DIFF_FILES} file diffs can be queried at once; split into batches or use fileOffset/fileLimit"
                    ));
                }
            }
        }
    } else if has_paths_array {
        return tool_error("`paths` must be an array of path strings");
    }

    if let Some(m) = meta {
        let excluded: HashSet<&str> = m.excluded_files.iter().map(String::as_str).collect();
        let included: HashSet<&str> = m.included_files.iter().map(String::as_str).collect();
        for p in &explicit_paths {
            if excluded.contains(p.as_str()) {
                return tool_error(&format!("File {p} was excluded from this review scope by the user"));
            }
            if !included.is_empty() && !included.contains(p.as_str()) {
                return tool_error(&format!("File {p} is outside this review scope"));
            }
        }
    }

    if explicit_paths.is_empty() && has_paths_array {
        return tool_ok(
            "No diff changes found for the requested scope/path.",
            json!({
                "diff": "",
                "truncated": false,
                "fileOffset": 0,
                "filesCount": 0,
                "totalFiles": 0,
                "nextFileOffset": Value::Null,
            }),
        );
    }

    let has_explicit = !explicit_paths.is_empty();
    let file_offset = if has_explicit {
        0
    } else {
        args["fileOffset"].as_u64().unwrap_or(0) as usize
    };
    let file_limit = args["fileLimit"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, MAX_DIFF_FILES))
        .unwrap_or(DEFAULT_DIFF_FILES);

    let (target_paths, total_scope_files) = if has_explicit {
        let count = explicit_paths.len();
        (explicit_paths.clone(), count)
    } else {
        let list_params = scope_params_from_meta(meta, false, None);
        let list_res = match crate::gitops::review_scope(&caller.cwd, &list_params) {
            Ok(r) => r,
            Err(e) => return tool_error(&format!("Failed to read code diff: {e}")),
        };
        if let Some(err) = list_res["error"].as_str() {
            return tool_error(err);
        }
        let all_files = filter_scope_files(list_res["files"].as_array().map(Vec::as_slice).unwrap_or(&[]), meta);
        let total_scope_files = all_files.len();
        let batch: Vec<String> = all_files
            .iter()
            .skip(file_offset)
            .take(file_limit)
            .filter_map(|f| f["path"].as_str().map(str::to_string))
            .collect();
        if batch.is_empty() {
            return tool_ok(
                "No diff changes found for the requested scope/path.",
                json!({
                    "diff": "",
                    "truncated": false,
                    "fileOffset": file_offset,
                    "filesCount": 0,
                    "totalFiles": total_scope_files,
                    "nextFileOffset": Value::Null,
                }),
            );
        }
        (batch, total_scope_files)
    };

    let params = scope_params_from_meta(meta, true, Some(&target_paths));
    let res = match crate::gitops::review_scope(&caller.cwd, &params) {
        Ok(r) => r,
        Err(e) => return tool_error(&format!("Failed to read code diff: {e}")),
    };
    if let Some(err) = res["error"].as_str() {
        return tool_error(err);
    }

    let files = filter_scope_files(res["files"].as_array().map(Vec::as_slice).unwrap_or(&[]), meta);
    if files.is_empty() {
        return tool_ok(
            "No diff changes found for the requested scope/path.",
            json!({
                "diff": "",
                "truncated": false,
                "fileOffset": file_offset,
                "filesCount": 0,
                "totalFiles": total_scope_files,
                "nextFileOffset": Value::Null,
            }),
        );
    }

    let mut combined = String::new();
    for f in &files {
        let p = f["path"].as_str().unwrap_or("");
        let display_path = match f["oldPath"].as_str() {
            Some(old) if !old.is_empty() => format!("{old} -> {p}"),
            _ => p.to_string(),
        };
        let st = f["status"].as_str().unwrap_or("M");
        let bin = f["binary"].as_bool().unwrap_or(false);
        let diff = f["diff"].as_str().unwrap_or("");
        if !combined.is_empty() {
            combined.push('\n');
        }
        if bin {
            combined.push_str(&format!("=== [{st}] {display_path} (binary file) ===\n"));
        } else if diff.trim().is_empty() {
            combined.push_str(&format!("=== [{st}] {display_path} (diff omitted: >200KB or empty; read the file directly to inspect lines) ===\n"));
        } else {
            combined.push_str(&format!("=== [{st}] {display_path} ===\n{diff}"));
            if !diff.ends_with('\n') {
                combined.push('\n');
            }
        }
    }

    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let max_chars = args["maxChars"]
        .as_u64()
        .map(|n| (n as usize).clamp(400, MAX_DIFF_CHARS))
        .unwrap_or(DEFAULT_DIFF_CHARS);
    let total_chars = combined.chars().count();
    let (chunk, chunk_chars, truncated) = slice_chars(&combined, offset, max_chars);
    let next_offset = truncated.then(|| offset + chunk_chars);
    let next_file_offset =
        (!has_explicit && file_offset + target_paths.len() < total_scope_files).then(|| file_offset + target_paths.len());

    let mut text = chunk;
    if let Some(next) = next_offset {
        let mut hint_obj = serde_json::Map::new();
        if explicit_paths.len() == 1 {
            hint_obj.insert("path".into(), json!(explicit_paths[0]));
        } else if !explicit_paths.is_empty() {
            hint_obj.insert("paths".into(), json!(explicit_paths));
        } else {
            if file_offset > 0 {
                hint_obj.insert("fileOffset".into(), json!(file_offset));
            }
            if file_limit != DEFAULT_DIFF_FILES {
                hint_obj.insert("fileLimit".into(), json!(file_limit));
            }
        }
        hint_obj.insert("offset".into(), json!(next));
        let hint_arg = Value::Object(hint_obj).to_string();
        let batch_note = next_file_offset
            .map(|nf| format!("; or fileOffset={nf} for files {}-{}", nf + 1, total_scope_files))
            .unwrap_or_default();
        text.push_str(&format!(
            "\n[truncated at offset={offset}, totalChars={total_chars}; call review_diff({hint_arg}) for more{batch_note}]"
        ));
    } else if let Some(next_f) = next_file_offset {
        let mut next_obj = serde_json::Map::new();
        next_obj.insert("fileOffset".into(), json!(next_f));
        if file_limit != DEFAULT_DIFF_FILES {
            next_obj.insert("fileLimit".into(), json!(file_limit));
        }
        let next_arg = Value::Object(next_obj).to_string();
        text.push_str(&format!(
            "\n[showing files {}-{} of {total_scope_files}; call review_diff({next_arg}) for the next batch, or pass path/paths for specific files]",
            file_offset + 1,
            file_offset + target_paths.len(),
        ));
    }

    tool_ok(
        &text,
        json!({
            "offset": offset,
            "totalChars": total_chars,
            "truncated": truncated,
            "nextOffset": next_offset,
            "fileOffset": file_offset,
            "filesCount": files.len(),
            "totalFiles": total_scope_files,
            "nextFileOffset": next_file_offset,
        }),
    )
}

fn slice_chars(s: &str, offset: usize, max_chars: usize) -> (String, usize, bool) {
    let mut iter = s.chars();
    for _ in 0..offset {
        if iter.next().is_none() {
            return (String::new(), 0, false);
        }
    }
    let mut out = String::new();
    let mut count = 0usize;
    for _ in 0..max_chars {
        match iter.next() {
            Some(c) => {
                out.push(c);
                count += 1;
            }
            None => return (out, count, false),
        }
    }
    let truncated = iter.next().is_some();
    (out, count, truncated)
}

#[allow(dead_code)]
fn proxy_args(home: Option<std::ffi::OsString>, sid: &str, ticket_path: &Path) -> Vec<String> {
    crate::mcp::proxy_args(home, "review-mcp", sid, &[], ticket_path)
}

fn tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "name": "review_scope",
            "description": "List the files and metadata in the active code review scope (respecting user exclusions). Supports path/glob filtering and offset/limit pagination. Strictly read-only.",
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Optional repo-relative directory or file prefix filter"},
                    "glob": {"type": "string", "description": "Optional comma-separated file globs (e.g. '*.rs,app/src/**/*.ts')"},
                    "offset": {"type": "integer", "minimum": 0, "description": "File offset for pagination (default: 0)"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Max files per page (default: 200)"}
                }
            }
        }),
        json!({
            "name": "review_diff",
            "description": "Read unified git diffs for the active review scope, a single path, or a batch of paths. Supports file-batch pagination (fileOffset/fileLimit) and character pagination (offset/maxChars). Strictly read-only.",
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Optional repo-relative path to inspect a single file's diff"},
                    "paths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "maxItems": 100,
                        "description": "Optional list of repo-relative paths to fetch diffs for in one batch"
                    },
                    "fileOffset": {"type": "integer", "minimum": 0, "description": "File batch start index when browsing the scope (default: 0)"},
                    "fileLimit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Number of files per batch when browsing the scope (default: 20)"},
                    "offset": {"type": "integer", "minimum": 0, "description": "Character offset within the current diff batch"},
                    "maxChars": {"type": "integer", "minimum": 400, "maximum": 48000, "description": "Max characters per call (default: 24000)"}
                }
            }
        }),
    ]
}

/// Entry point for `yi-agentd review-mcp --session <sid> --ticket-file <path>`.
pub fn proxy_main(args: &[String]) -> Result<()> {
    run_stdio_proxy(
        args,
        StdioProxyConfig {
            method: yi_proto::methods::REVIEW_MCP,
            timeout_secs: 30,
            missing_ticket_err: "Missing code review connection ticket",
            invalid_ticket_err: "Invalid code review connection ticket",
            require_server: false,
        },
    )
}

/// True when `extra_args` carries the injected `yi_review` MCP server (Claude / Codex).
pub fn has_in_args(extra_args: &[String]) -> bool {
    extra_args.iter().any(|a| a.contains(SERVER))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use yi_proto::{SessionMode, SessionStatus, ToolKind, Usage};

    fn test_session(cwd: &Path, review: Option<ReviewMeta>) -> SessionInfo {
        SessionInfo {
            id: "rev-1".into(),
            agent: None,
            tool: ToolKind::Codex,
            mode: SessionMode::Structured,
            cwd: cwd.to_string_lossy().into_owned(),
            title: "Review".into(),
            title_auto: false,
            status: SessionStatus::Running,
            external_id: None,
            created_at: 1,
            updated_at: 1,
            last_process_error_at: None,
            last_seq: 0,
            pending_permissions: 0,
            usage: Usage::default(),
            model: None,
            command: None,
            context_percent: None,
            permission_mode: Some("plan".into()),
            effort: None,
            model_config_options: vec![],
            model_config_pending: false,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: Some("p-1".into()),
            workspace_dir: None,
            side_chat: true,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: false,
            browser_use: false,
            browser_profile_id: None,
            pending: None,
            turn: None,
            bot: None,
            client_mcp: vec![],
            append_system_prompt: None,
            account_id: None,
            account_label: None,
            checkpoints: vec![],
            review,
            collab: None,
            worktree: None,
            browser: None,
            acp_agent_id: None,
            acp_agent_name: None,
            ai_dispatched: false,
            user_taken_over: false,
            active_schedule_count: 0,
            schedule_count: Some(0),
        }
    }

    fn init_repo(repo: &Path) -> impl Fn(&[&str]) + '_ {
        let run = move |args: &[&str]| {
            let st = Command::new("git")
                .args(args)
                .current_dir(repo)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        run
    }

    fn text(v: &Value) -> &str {
        v["content"][0]["text"].as_str().unwrap()
    }

    #[test]
    fn scope_diff_and_containment() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let run = init_repo(repo);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        std::fs::write(repo.join("src/skip.lock"), "lock v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        std::fs::write(repo.join("src/a.rs"), "fn alpha() {\n    println!(\"changed\");\n}\nfn beta() {}\n").unwrap();
        std::fs::write(repo.join("src/skip.lock"), "lock v2\n").unwrap();
        std::fs::write(repo.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

        let sess = test_session(
            repo,
            Some(ReviewMeta {
                scope: "uncommitted".into(),
                included_files: vec!["src/a.rs".into()],
                excluded_files: vec!["src/skip.lock".into()],
                scope_label: Some("Uncommitted".into()),
                ..Default::default()
            }),
        );

        let sc = call_with_session(&sess, "review_scope", &json!({}));
        assert_eq!(sc["isError"], false);
        let sc_text = text(&sc);
        assert!(sc_text.contains("src/a.rs") && !sc_text.contains("src/skip.lock"), "{sc_text}");
        assert_eq!(sc["structuredContent"]["totalFiles"], 1);

        let df = call_with_session(&sess, "review_diff", &json!({ "maxChars": 400 }));
        assert_eq!(df["isError"], false);
        assert!(text(&df).contains("changed"));

        let excl = call_with_session(&sess, "review_diff", &json!({ "path": "src/skip.lock" }));
        assert_eq!(excl["isError"], true);
        let excl_batch = call_with_session(&sess, "review_diff", &json!({ "paths": ["src/a.rs", "src/skip.lock"] }));
        assert_eq!(excl_batch["isError"], true);
        let out_of_scope = call_with_session(&sess, "review_diff", &json!({ "path": "bin.dat" }));
        assert_eq!(out_of_scope["isError"], true);

        let trav = call_with_session(&sess, "review_diff", &json!({ "path": "../etc/passwd" }));
        assert_eq!(trav["isError"], true);
        let abs = call_with_session(&sess, "review_scope", &json!({ "path": "/etc" }));
        assert_eq!(abs["isError"], true);

        // Reading and searching moved to the tools' own native read/grep: the old tools are gone.
        for gone in ["review_read_file", "review_grep"] {
            let r = call_with_session(&sess, gone, &json!({ "path": "src/a.rs", "pattern": "beta" }));
            assert_eq!(r["isError"], true, "{gone}");
        }
        let names: Vec<String> = tool_schemas().iter().filter_map(|t| t["name"].as_str().map(str::to_string)).collect();
        assert_eq!(names, vec!["review_scope", "review_diff"]);

        let rmcp = ReviewMcp::new(dir.path().join("tickets"));
        rmcp.ensure_session("s1").unwrap();
        assert!(rmcp.authorizes("s1", "mcp__yi_review__review_diff"));
        assert!(rmcp.authorizes("s1", "mcp__yi_review__review_scope"));
        assert!(!rmcp.authorizes("s1", "mcp__yi_review__review_read_file"));
        assert!(!rmcp.authorizes("s1", "mcp__yi_review__review_grep"));
        assert!(!rmcp.authorizes("s1", "mcp__yi_review__unknown"));
        assert!(!rmcp.authorizes("s2", "mcp__yi_review__review_diff"));
    }

    #[test]
    fn scope_filters_and_paginates() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let run = init_repo(repo);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("keep.txt"), "k\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        for i in 0..5 {
            std::fs::write(repo.join(format!("src/f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
        }
        std::fs::write(repo.join("docs/guide.md"), "# guide\n").unwrap();

        let sess = test_session(repo, Some(ReviewMeta { scope: "uncommitted".into(), ..Default::default() }));

        let p1 = call_with_session(&sess, "review_scope", &json!({ "limit": 2 }));
        assert_eq!(p1["isError"], false);
        let sc = &p1["structuredContent"];
        assert_eq!(sc["totalFiles"], 6);
        assert_eq!(sc["returned"], 2);
        assert_eq!(sc["files"].as_array().unwrap().len(), 2, "structured files must only carry the page");
        assert_eq!(sc["truncated"], true);
        assert_eq!(sc["nextOffset"], 2);
        assert!(text(&p1).contains("\"offset\":2"), "{}", text(&p1));

        let last = call_with_session(&sess, "review_scope", &json!({ "offset": 4, "limit": 2 }));
        assert_eq!(last["structuredContent"]["returned"], 2);
        assert_eq!(last["structuredContent"]["truncated"], false);
        assert!(last["structuredContent"]["nextOffset"].is_null());

        let past = call_with_session(&sess, "review_scope", &json!({ "offset": 50 }));
        assert_eq!(past["isError"], false);
        assert_eq!(past["structuredContent"]["returned"], 0);

        let by_dir = call_with_session(&sess, "review_scope", &json!({ "path": "docs" }));
        assert_eq!(by_dir["structuredContent"]["totalFiles"], 1);
        assert_eq!(by_dir["structuredContent"]["files"][0]["path"], "docs/guide.md");

        let by_glob = call_with_session(&sess, "review_scope", &json!({ "glob": "*.rs" }));
        assert_eq!(by_glob["structuredContent"]["totalFiles"], 5);

        let none = call_with_session(&sess, "review_scope", &json!({ "glob": "*.go" }));
        assert_eq!(none["structuredContent"]["totalFiles"], 0);
    }

    #[test]
    fn diff_batches_files_and_characters() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let run = init_repo(repo);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        for i in 0..5 {
            std::fs::write(repo.join(format!("src/f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        for i in 0..5 {
            let body: String = (0..40).map(|n| format!("// marker_{i} line {n}\n")).collect();
            std::fs::write(repo.join(format!("src/f{i}.rs")), format!("fn f{i}() {{}}\n{body}")).unwrap();
        }

        let sess = test_session(repo, Some(ReviewMeta { scope: "uncommitted".into(), ..Default::default() }));

        // Explicit batch of paths: both diffs, nothing else.
        let two = call_with_session(&sess, "review_diff", &json!({ "paths": ["src/f1.rs", "./src/f3.rs", "src/f1.rs"], "maxChars": 48000 }));
        assert_eq!(two["isError"], false);
        let t = text(&two);
        assert!(t.contains("marker_1") && t.contains("marker_3"), "{t}");
        assert!(!t.contains("marker_0") && !t.contains("marker_2"), "{t}");
        assert_eq!(two["structuredContent"]["filesCount"], 2);
        assert!(two["structuredContent"]["nextFileOffset"].is_null());

        // Browsing the scope in file batches.
        let b1 = call_with_session(&sess, "review_diff", &json!({ "fileLimit": 2, "maxChars": 48000 }));
        assert_eq!(b1["structuredContent"]["totalFiles"], 5);
        assert_eq!(b1["structuredContent"]["filesCount"], 2);
        assert_eq!(b1["structuredContent"]["nextFileOffset"], 2);
        assert!(text(&b1).contains("\"fileOffset\":2"), "{}", text(&b1));
        let b3 = call_with_session(&sess, "review_diff", &json!({ "fileOffset": 4, "fileLimit": 2, "maxChars": 48000 }));
        assert_eq!(b3["structuredContent"]["filesCount"], 1);
        assert!(b3["structuredContent"]["nextFileOffset"].is_null());
        assert!(text(&b3).contains("marker_4"));
        let past = call_with_session(&sess, "review_diff", &json!({ "fileOffset": 9 }));
        assert_eq!(past["isError"], false);
        assert_eq!(past["structuredContent"]["filesCount"], 0);

        // Character pagination inside one file's diff.
        let c1 = call_with_session(&sess, "review_diff", &json!({ "path": "src/f0.rs", "maxChars": 400 }));
        let sc = &c1["structuredContent"];
        assert_eq!(sc["truncated"], true);
        assert_eq!(sc["nextOffset"], 400);
        assert!(sc["totalChars"].as_u64().unwrap() > 400);
        let c2 = call_with_session(&sess, "review_diff", &json!({ "path": "src/f0.rs", "maxChars": 400, "offset": 400 }));
        assert_eq!(c2["structuredContent"]["offset"], 400);

        // Too many explicit paths and malformed arrays are rejected.
        let many: Vec<String> = (0..=MAX_DIFF_FILES).map(|i| format!("src/x{i}.rs")).collect();
        assert_eq!(call_with_session(&sess, "review_diff", &json!({ "paths": many }))["isError"], true);
        assert_eq!(call_with_session(&sess, "review_diff", &json!({ "paths": "src/f0.rs" }))["isError"], true);
        assert_eq!(call_with_session(&sess, "review_diff", &json!({ "paths": [1] }))["isError"], true);
    }

    #[test]
    fn large_included_list_never_leaks_excluded_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let run = init_repo(repo);
        std::fs::write(repo.join("base.txt"), "b\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        let mut included = Vec::new();
        for i in 0..210 {
            let name = format!("f{i:03}.txt");
            std::fs::write(repo.join(&name), format!("v{i}\n")).unwrap();
            included.push(name);
        }
        let sess = test_session(
            repo,
            Some(ReviewMeta {
                scope: "uncommitted".into(),
                included_files: included,
                excluded_files: vec!["f007.txt".into()],
                ..Default::default()
            }),
        );
        let sc = call_with_session(&sess, "review_scope", &json!({ "limit": 500 }));
        assert_eq!(sc["structuredContent"]["totalFiles"], 209);
        assert!(!text(&sc).contains("f007.txt"));
        let mut offset = 0;
        loop {
            let df = call_with_session(&sess, "review_diff", &json!({ "fileOffset": offset, "fileLimit": 100, "maxChars": 48000 }));
            assert_eq!(df["isError"], false);
            assert!(!text(&df).contains("f007.txt"), "excluded file leaked at fileOffset={offset}");
            match df["structuredContent"]["nextFileOffset"].as_u64() {
                Some(n) => offset = n as usize,
                None => break,
            }
        }
        assert_eq!(offset, 200);
    }
}
