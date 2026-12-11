//! Atomic conversation + workspace checkpoint rewind (`session.rewind`, `session.rewindUndo`),
//! arbitrary-turn session forking (`session.fork`), and worktree-shared terminal cleanup.

use super::*;

const CONTEXT_DIGEST_MAX_CHARS: usize = 14_000;

/// Best-effort Level-1 native session log clone + truncation for JSONL-based providers
/// (Claude, Codex, Qoder, CodeBuddy): clones the tool's session file into a fresh UUID filename in
/// the same directory, stopping cleanly before the `(keep_user_turns + 1)`-th real user turn and
/// rewriting session id metadata so the resumed tool keeps full native tool context and prompt cache.
pub(super) fn truncate_native_jsonl_content(
    tool: ToolKind,
    raw: &str,
    keep_user_turns: usize,
    new_ext_id: &str,
) -> Option<String> {
    if keep_user_turns == 0 {
        return None;
    }
    let mut kept_lines: Vec<String> = Vec::new();
    let mut seen_users = 0usize;
    // Codex writes `turn_context` / `response_item(role:"user")` lines right before the turn's `event_msg`;
    // remember where that prelude started so truncating at turn N removes the entire discarded turn cleanly.
    let mut codex_turn_prelude_idx: Option<usize> = None;
    // Track whether the last kept main-chain Claude/Qoder message had an unclosed `tool_use` block.
    let mut claude_has_open_tool_use = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(mut val) = serde_json::from_str::<Value>(trimmed) else {
            kept_lines.push(line.to_string());
            continue;
        };

        let is_user_turn = match tool {
            ToolKind::Codex => {
                if val["type"].as_str() == Some("event_msg") {
                    let pl = &val["payload"];
                    match pl["type"].as_str() {
                        Some("user_message") => pl["message"]
                            .as_str()
                            .map(str::trim)
                            .is_some_and(|t| !t.is_empty() && !t.starts_with('<')),
                        Some("item_completed") if pl["item"]["type"].as_str() == Some("UserMessage") => true,
                        _ => false,
                    }
                } else {
                    false
                }
            }
            ToolKind::Claude | ToolKind::Qoder => {
                let sidechain = val["isSidechain"].as_bool().unwrap_or(false);
                let is_meta = val["isMeta"].as_bool().unwrap_or(false);
                if !sidechain && !is_meta && val["type"].as_str() == Some("user") {
                    let c = &val["message"]["content"];
                    if let Some(s) = c.as_str() {
                        let t = s.trim();
                        !t.is_empty() && !t.starts_with("<local-command") && !t.starts_with("<command-")
                    } else if let Some(arr) = c.as_array() {
                        !arr.is_empty() && !arr.iter().all(|b| b["type"].as_str() == Some("tool_result"))
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            ToolKind::Codebuddy => {
                val["type"].as_str() == Some("message") && val["role"].as_str() == Some("user")
            }
            _ => false,
        };

        if is_user_turn {
            if seen_users >= keep_user_turns {
                if tool == ToolKind::Codex {
                    if let Some(cut) = codex_turn_prelude_idx {
                        kept_lines.truncate(cut);
                    }
                }
                break;
            }
            seen_users += 1;
            codex_turn_prelude_idx = None;
        } else if tool == ToolKind::Codex {
            let is_prelude = val["type"].as_str() == Some("turn_context")
                || (val["type"].as_str() == Some("response_item")
                    && val["payload"]["type"].as_str() == Some("message")
                    && val["payload"]["role"].as_str() == Some("user"));
            if is_prelude {
                if codex_turn_prelude_idx.is_none() {
                    codex_turn_prelude_idx = Some(kept_lines.len());
                }
            } else if matches!(val["type"].as_str(), Some("response_item" | "event_msg")) {
                codex_turn_prelude_idx = None;
            }
        }

        if matches!(tool, ToolKind::Claude | ToolKind::Qoder)
            && !val["isSidechain"].as_bool().unwrap_or(false)
        {
            match val["type"].as_str() {
                Some("assistant") => {
                    claude_has_open_tool_use = val["message"]["content"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|b| b["type"].as_str() == Some("tool_use")));
                }
                Some("user") => {
                    claude_has_open_tool_use = false;
                }
                _ => {}
            }
        }

        // Rewrite embedded session id fields so the cloned file belongs cleanly to `new_ext_id`
        match tool {
            ToolKind::Codex => {
                if val["type"].as_str() == Some("session_meta") {
                    if let Some(obj) = val["payload"].as_object_mut() {
                        obj.insert("id".into(), Value::String(new_ext_id.to_string()));
                    }
                }
            }
            ToolKind::Claude | ToolKind::Qoder | ToolKind::Codebuddy => {
                if let Some(obj) = val.as_object_mut() {
                    if obj.contains_key("sessionId") {
                        obj.insert("sessionId".into(), Value::String(new_ext_id.to_string()));
                    }
                }
            }
            _ => {}
        }
        if let Ok(s) = serde_json::to_string(&val) {
            kept_lines.push(s);
        }
    }

    if seen_users < keep_user_turns || kept_lines.is_empty() || claude_has_open_tool_use {
        return None;
    }
    let mut body = kept_lines.join("\n");
    body.push('\n');
    Some(body)
}

fn clone_truncated_native_history(
    hub: &Hub,
    info: &SessionInfo,
    keep_user_turns: usize,
) -> Option<String> {
    if keep_user_turns == 0 {
        return None;
    }
    if !matches!(
        info.tool,
        ToolKind::Claude | ToolKind::Codex | ToolKind::Qoder | ToolKind::Codebuddy
    ) {
        return None;
    }
    let old_ext_id = info.external_id.as_deref().filter(|s| !s.is_empty())?;
    let data_dir = info
        .account_id
        .as_deref()
        .map(|aid| hub.accounts.profile_home(info.tool, aid))
        .filter(|p| p.is_dir());
    let src_path = crate::history::find_tool_file_in(info.tool, old_ext_id, data_dir.as_deref())
        .or_else(|| crate::history::session_file(info.tool, old_ext_id))?;
    let raw = std::fs::read_to_string(&src_path).ok()?;
    let new_ext_id = uuid::Uuid::new_v4().to_string();
    let body = truncate_native_jsonl_content(info.tool, &raw, keep_user_turns, &new_ext_id)?;
    let parent = src_path.parent()?;
    let dst_name = match info.tool {
        ToolKind::Codex => {
            let stem = src_path.file_stem()?.to_string_lossy();
            if let Some(replaced) = stem.strip_suffix(old_ext_id) {
                format!("{replaced}{new_ext_id}.jsonl")
            } else {
                format!("rollout-fork-{new_ext_id}.jsonl")
            }
        }
        _ => format!("{new_ext_id}.jsonl"),
    };
    let dst_path = parent.join(dst_name);
    std::fs::write(&dst_path, body).ok()?;
    crate::util::restrict_file(&dst_path);
    Some(new_ext_id)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedUndoScope {
    ts: i64,
    paths: Option<Vec<String>>,
}

fn undo_scopes_path() -> std::path::PathBuf {
    crate::paths::home().join("rewind-undo-scopes.json")
}

fn load_undo_scopes_map() -> std::collections::BTreeMap<String, PersistedUndoScope> {
    let Ok(raw) = std::fs::read_to_string(undo_scopes_path()) else {
        return Default::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_undo_scopes_map(map: &std::collections::BTreeMap<String, PersistedUndoScope>) {
    let p = undo_scopes_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(map) {
        let _ = std::fs::write(&p, text);
        crate::util::restrict_file(&p);
    }
}

fn persist_undo_scope(undo_ref: &str, paths: Option<&[String]>) {
    let now = now_ms();
    let cutoff = now - 7 * 24 * 60 * 60 * 1000;
    let mut map = load_undo_scopes_map();
    map.retain(|_, v| v.ts >= cutoff);
    map.insert(
        undo_ref.to_string(),
        PersistedUndoScope {
            ts: now,
            paths: paths.map(|ps| ps.to_vec()),
        },
    );
    save_undo_scopes_map(&map);
}

fn read_persisted_undo_scope(undo_ref: &str) -> Option<Option<Vec<String>>> {
    load_undo_scopes_map().get(undo_ref).map(|e| e.paths.clone())
}

fn delete_persisted_undo_scope(undo_ref: &str) {
    let mut map = load_undo_scopes_map();
    if map.remove(undo_ref).is_some() {
        save_undo_scopes_map(&map);
    }
}

fn has_sibling_session_in_worktree(hub: &Hub, id: &str, cwd: &str) -> bool {
    let target_wt_key = super::emit::checkpoint_worktree_key(cwd);
    let snap: Vec<Arc<SessionRt>> = hub.sessions.lock().unwrap().values().cloned().collect();
    snap.into_iter().any(|other| {
        let oi = other.info.lock().unwrap();
        oi.id != id
            && oi.parent_id.is_none()
            && oi.workspace_dir.is_none()
            && oi.tool.has_process()
            && oi.tool != ToolKind::Shell
            && super::emit::checkpoint_worktree_key(&oi.cwd) == target_wt_key
    })
}

/// Check if any other non-shell session is actively running in the same worktree root.
fn ensure_no_concurrent_busy_session(hub: &Hub, id: &str, cwd: &str) -> Result<()> {
    let target_wt_key = super::emit::checkpoint_worktree_key(cwd);
    let sessions_snap: Vec<Arc<SessionRt>> = hub.sessions.lock().unwrap().values().cloned().collect();
    for other in sessions_snap {
        let oi = other.info.lock().unwrap().clone();
        if oi.id == id || !oi.tool.has_process() || oi.tool == ToolKind::Shell || oi.workspace_dir.is_some() {
            continue;
        }
        let other_busy = matches!(
            oi.status,
            SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting
        );
        if other_busy && super::emit::checkpoint_worktree_key(&oi.cwd) == target_wt_key {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "rewind.concurrentSessionBusy",
                "Another session is currently running in this workspace; wait or stop it before restoring files",
            )
            .into());
        }
    }
    Ok(())
}

/// Build a compact structured conversation digest from persisted events for rewind/fork context carryover.
fn build_context_digest(tag: &str, intro: &str, events: &[Event]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for ev in events {
        match &ev.body {
            EventBody::UserMessage { text, origin, .. } => {
                if origin.as_deref() == Some("bot-engine") {
                    continue;
                }
                let cleaned = strip_handoff_prefix(text).trim();
                if !cleaned.is_empty() {
                    lines.push(format!("User (seq {}): {}", ev.seq, truncate(cleaned, 1200)));
                }
            }
            EventBody::AssistantText { text, .. } => {
                let cleaned = text.trim();
                if !cleaned.is_empty() {
                    lines.push(format!("Assistant (seq {}): {}", ev.seq, truncate(cleaned, 1500)));
                }
            }
            EventBody::ToolCall { name, title, diffs, .. } => {
                if !diffs.is_empty() {
                    let paths: Vec<&str> = diffs.iter().map(|d| d.path.as_str()).take(8).collect();
                    lines.push(format!("Tool {name} edited: {}", paths.join(", ")));
                } else if !title.trim().is_empty() {
                    lines.push(format!("Tool {name}: {}", truncate(title.trim(), 200)));
                }
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        return None;
    }
    // Keep the first goal plus the newest entries within budget.
    let mut kept: Vec<String> = Vec::new();
    let mut budget = CONTEXT_DIGEST_MAX_CHARS;
    if let Some(first) = lines.first() {
        let len = first.chars().count();
        if len + 2 <= budget {
            kept.push(first.clone());
            budget -= len + 2;
        }
    }
    let mut tail: Vec<String> = Vec::new();
    for line in lines.iter().skip(1).rev() {
        let len = line.chars().count();
        if len + 2 > budget {
            break;
        }
        tail.push(line.clone());
        budget -= len + 2;
    }
    tail.reverse();
    kept.extend(tail);
    Some(format!("<{tag}>\n{intro}\n\n{}\n</{tag}>", kept.join("\n\n")))
}

impl Hub {
    /// Rewind a structured session back to before `target_user_seq`, optionally restoring workspace files
    /// from the turn's pre-turn hidden git checkpoint (`refs/yi/checkpoints/<sid>/...`).
    pub fn rewind(
        self: &Arc<Self>,
        id: &str,
        target_user_seq: i64,
        restore_files: bool,
    ) -> Result<Value> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        let info = rt.info.lock().unwrap().clone();
        if !info.tool.has_process() || info.mode != SessionMode::Structured {
            return Err(AppError::unsupported(
                "rewind.unsupportedSession",
                "Only structured chat sessions can be rewound",
            )
            .into());
        }
        let busy = matches!(
            info.status,
            SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting
        );
        if busy || !info.background_tasks.is_empty() {
            return Err(AppError::busy(
                "rewind.sessionBusy",
                "Stop the active turn or background tasks before rewinding",
            )
            .into());
        }

        // Load all persisted events up to target_user_seq to find the target prompt & build carryover digest.
        let events = self.store.events_up_to(id, Some(target_user_seq), 50_000)?;
        let Some(target_ev) = events.iter().find(|e| e.seq == target_user_seq) else {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "rewind.targetNotFound",
                "Target user message was not found",
            )
            .into());
        };
        let (restored_text, restored_img_refs) = match &target_ev.body {
            EventBody::UserMessage { text, images, .. } => (text.clone(), images.clone()),
            _ => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "rewind.notUserMessage",
                    "Rewind target must be a user message",
                )
                .into());
            }
        };

        let target_turn: u32 = events
            .iter()
            .filter(|e| matches!(e.body, EventBody::UserMessage { .. }))
            .count()
            .max(1) as u32;

        // Read attached images from disk BEFORE any state mutation.
        let restored_images: Vec<Value> = restored_img_refs
            .iter()
            .filter_map(|r| self.image(id, &r.id).ok())
            .collect();

        // Check concurrent busy sessions in the same worktree root before restoring files.
        let mut undo_ref: Option<String> = None;
        let mut undo_only_paths: Option<Vec<String>> = None;
        let mut files_restored = false;
        let mut restored_file_count = 0u32;
        if restore_files {
            ensure_no_concurrent_busy_session(self, id, &info.cwd)?;

            // Collect finalized checkpoints AND any unfinalized active checkpoint (e.g. from a killed/crashed turn)
            let active_ckpt_fallback: Option<TurnCheckpoint> = {
                let turn_rt = rt.turn.lock().unwrap();
                turn_rt.active_checkpoint.as_ref().and_then(|ac| {
                    (ac.user_seq >= target_user_seq).then(|| TurnCheckpoint {
                        turn: ac.turn,
                        user_seq: ac.user_seq,
                        turn_end_seq: None,
                        base_ref: ac.base_ref.clone(),
                        end_ref: None,
                        files_changed: 0,
                        added: 0,
                        deleted: 0,
                        paths: if ac.shared_concurrent {
                            let mut rels = std::collections::BTreeSet::new();
                            for raw in turn_rt.turn_files.iter() {
                                if let Some(rel) = crate::gitops::normalize_repo_rel(&info.cwd, raw) {
                                    rels.insert(rel);
                                }
                            }
                            rels.into_iter().collect()
                        } else {
                            vec![]
                        },
                    })
                })
            };
            let target_ckpt = info
                .checkpoints
                .iter()
                .find(|c| c.user_seq == target_user_seq)
                .or_else(|| info.checkpoints.iter().find(|c| c.user_seq >= target_user_seq))
                .cloned()
                .or(active_ckpt_fallback.clone());
            if let Some(ckpt) = target_ckpt {
                // Check if any checkpoint from target onward was restricted to per-session paths (shared directory mode)
                let mut affected: Vec<TurnCheckpoint> = info
                    .checkpoints
                    .iter()
                    .filter(|c| c.user_seq >= ckpt.user_seq)
                    .cloned()
                    .collect();
                if let Some(ac) = active_ckpt_fallback {
                    if !affected.iter().any(|c| c.user_seq == ac.user_seq) {
                        affected.push(ac);
                    }
                }
                let restricted = affected.iter().any(|c| !c.paths.is_empty());
                let only_paths: Option<Vec<String>> = if restricted {
                    let mut set = std::collections::BTreeSet::new();
                    for c in &affected {
                        for p in &c.paths {
                            set.insert(p.clone());
                        }
                    }
                    Some(set.into_iter().collect())
                } else {
                    None
                };

                // Capture safety undo snapshot BEFORE mutating disk
                let uref = format!(
                    "{}{id}/undo-{}",
                    crate::gitops::CHECKPOINT_PREFIX,
                    now_ms()
                );
                if let Ok(Some(_)) = crate::gitops::capture_checkpoint(&info.cwd, &uref) {
                    undo_ref = Some(uref.clone());
                    undo_only_paths = only_paths.clone();
                }
                match crate::gitops::restore_checkpoint(&info.cwd, &ckpt.base_ref, only_paths.as_deref()) {
                    Ok(count) => {
                        files_restored = true;
                        restored_file_count = count;
                    }
                    Err(e) => {
                        if let Some(ref u) = undo_ref {
                            let _ = crate::gitops::restore_checkpoint(&info.cwd, u, only_paths.as_deref());
                            crate::gitops::delete_ref(&info.cwd, u);
                        }
                        return Err(e);
                    }
                }
            }
        }

        // Retire any live idle tool process so the next turn starts cleanly with the rewound context.
        let retired_tx = rt.proc.lock().unwrap().retire_cmd();
        if let Some(tx) = retired_tx {
            let _ = tx.send(AdapterCmd::Kill);
        }

        // Build carryover context from events strictly BEFORE target_user_seq:
        // Prefer Level-1 native JSONL clone/truncation when supported, falling back to `<yi-rewind-context>` digest.
        let prior_events: Vec<Event> = events.into_iter().filter(|e| e.seq < target_user_seq).collect();
        let prior_user_turns = prior_events
            .iter()
            .filter(|e| matches!(e.body, EventBody::UserMessage { .. }))
            .count();
        let native_ext_id = clone_truncated_native_history(self, &info, prior_user_turns);
        let digest = if native_ext_id.is_some() {
            None
        } else {
            build_context_digest(
                "yi-rewind-context",
                "The user rewound this conversation to an earlier turn. The events below are the authoritative conversation history that remains valid; ignore any later work that was undone.",
                &prior_events,
            )
        };

        let (updated_info, stale_refs) = {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::not_found("Session was deleted").into());
            }
            let mut removed_refs = Vec::new();
            let updated = {
                let mut i = rt.info.lock().unwrap();
                i.external_id = native_ext_id;
                i.synced_users = None;
                i.status = SessionStatus::Exited;
                i.pending_permissions = 0;
                i.pending = None;
                i.turn = None;
                i.restart_interrupted = false;
                i.auto_resume = None;
                i.auto_resume_paused = None;
                i.limit_hits = 0;
                let mut kept_ckpts = Vec::new();
                for c in i.checkpoints.drain(..) {
                    if c.user_seq >= target_user_seq {
                        removed_refs.push(c.base_ref);
                        if let Some(e) = c.end_ref {
                            removed_refs.push(e);
                        }
                    } else {
                        kept_ckpts.push(c);
                    }
                }
                i.checkpoints = kept_ckpts;
                i.updated_at = now_ms();
                i.clone()
            };
            {
                let mut turn_rt = rt.turn.lock().unwrap();
                turn_rt.pending_handoff = digest;
                turn_rt.live_text.clear();
                turn_rt.live_thinking.clear();
                turn_rt.last_text.clear();
                turn_rt.pending.clear();
                turn_rt.pending_briefs.clear();
                if let Some(ac) = turn_rt.active_checkpoint.take() {
                    removed_refs.push(ac.base_ref);
                }
                if let Some(ref u) = undo_ref {
                    turn_rt.undo_paths.insert(u.clone(), undo_only_paths.clone());
                    persist_undo_scope(u, undo_only_paths.as_deref());
                }
                turn_rt.resume_token = turn_rt.resume_token.wrapping_add(1);
                turn_rt.next_checkpoint_turn = updated.checkpoints.last().map(|c| c.turn).unwrap_or(0);
            }
            self.console_mcp.clear_pending_confirms(id);
            self.store.truncate_events_from(id, target_user_seq)?;
            self.store.save_session(&updated)?;
            self.broadcast_updated(&updated);
            (updated, removed_refs)
        };

        if !stale_refs.is_empty() {
            crate::gitops::delete_refs(&updated_info.cwd, &stale_refs);
        }

        self.emit(
            id,
            0,
            EventBody::Rewound {
                to_seq: target_user_seq,
                turn: target_turn,
                files_restored,
                undo_ref: undo_ref.clone(),
            },
        );
        let final_info = rt.info.lock().unwrap().clone();
        Ok(json!({
            "session": final_info,
            "restoredPrompt": {
                "text": restored_text,
                "images": restored_images,
            },
            "filesRestored": files_restored,
            "restoredFileCount": restored_file_count,
            "undoRef": undo_ref,
        }))
    }

    /// Undo a recent workspace file restore performed by `session.rewind`.
    pub fn rewind_undo(self: &Arc<Self>, id: &str, undo_ref: &str) -> Result<Value> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        let prefix = format!("{}{id}/undo-", crate::gitops::CHECKPOINT_PREFIX);
        if !undo_ref.starts_with(&prefix) || !crate::gitops::is_valid_checkpoint_ref(undo_ref) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "rewind.invalidUndoRef",
                "Invalid rewind undo snapshot reference",
            )
            .into());
        }
        let info = rt.info.lock().unwrap().clone();
        let busy = matches!(
            info.status,
            SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting
        );
        if busy || !info.background_tasks.is_empty() {
            return Err(AppError::busy(
                "rewind.sessionBusy",
                "Stop the active turn or background tasks before undoing rewind",
            )
            .into());
        }
        ensure_no_concurrent_busy_session(self, id, &info.cwd)?;
        let known_scope: Option<Option<Vec<String>>> = rt
            .turn
            .lock()
            .unwrap()
            .undo_paths
            .get(undo_ref)
            .cloned()
            .or_else(|| read_persisted_undo_scope(undo_ref));
        let scoped_paths: Option<Vec<String>> = match known_scope {
            Some(paths) => paths,
            None => {
                if has_sibling_session_in_worktree(self, id, &info.cwd) {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "rewind.undoScopeUnknown",
                        "Undo path scope is unavailable in a shared workspace; refusing to overwrite sibling session changes",
                    )
                    .into());
                }
                None
            }
        };
        let count = crate::gitops::restore_checkpoint(&info.cwd, undo_ref, scoped_paths.as_deref())?;
        rt.turn.lock().unwrap().undo_paths.remove(undo_ref);
        delete_persisted_undo_scope(undo_ref);
        crate::gitops::delete_ref(&info.cwd, undo_ref);
        Ok(json!({ "ok": true, "restoredFiles": count }))
    }

    /// Fork a structured session into a new top-level session through `through_seq` (or the latest event).
    pub fn fork(
        self: &Arc<Self>,
        id: &str,
        through_seq: Option<i64>,
        worktree: bool,
        worktree_base: Option<String>,
        title: Option<String>,
    ) -> Result<SessionInfo> {
        let src_rt = self.get(id)?;
        let src = src_rt.info.lock().unwrap().clone();
        if !src.tool.has_process() || src.mode != SessionMode::Structured {
            return Err(AppError::unsupported(
                "fork.unsupportedSession",
                "Only structured chat sessions can be forked",
            )
            .into());
        }
        let events = self.store.events_up_to(id, through_seq, 50_000)?;
        let base_title = src.title.trim();
        let fork_title = title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if base_title.is_empty() {
                    "Forked session".to_string()
                } else {
                    format!("{base_title} (Fork)")
                }
            });
        let new_id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        // Create the forked top-level session in the same directory or a fresh isolated worktree.
        let mut target_cwd = src.cwd.clone();
        let new_worktree: Option<SessionWorktree> = if worktree {
            let repo_cwd = src
                .worktree
                .as_ref()
                .map(|w| w.repo_root.as_str())
                .unwrap_or(src.cwd.as_str());
            let wt_root = crate::gitops::worktree_root(&self.settings.read().unwrap());
            let style = crate::gitops::effective_worktree_codename_style(&self.settings.read().unwrap());
            let codename = crate::gitops::pick_worktree_codename(&wt_root, repo_cwd, &new_id, style);
            let branch = crate::gitops::format_temporary_worktree_branch(&codename);
            let (wt_path, wt_meta) = crate::gitops::worktree_add_session(
                &wt_root,
                repo_cwd,
                &codename,
                None,
                Some(&branch),
                worktree_base.as_deref().or(src.worktree.as_ref().map(|w| w.branch.as_str())),
                true,
            )?;
            target_cwd = wt_path;
            Some(wt_meta)
        } else {
            crate::gitops::detect_existing_worktree(&target_cwd)
        };

        // Copy persisted event bodies (excluding ephemeral/cleared markers) into the forked session.
        let mut bodies: Vec<EventBody> = Vec::with_capacity(events.len() + 1);
        let mut image_ids: Vec<(String, String)> = Vec::new();
        for ev in &events {
            if ev.body.is_ephemeral() {
                continue;
            }
            if let EventBody::UserMessage { images, .. } = &ev.body {
                for img in images {
                    image_ids.push((img.id.clone(), img.mime_type.clone()));
                }
            }
            bodies.push(ev.body.clone());
        }

        // Copy referenced upload images so the forked timeline renders images cleanly.
        if safe_sid(id) && safe_sid(&new_id) && !image_ids.is_empty() {
            let src_dir = uploads_dir(id);
            let dst_dir = uploads_dir(&new_id);
            if src_dir.is_dir() && std::fs::create_dir_all(&dst_dir).is_ok() {
                for (img_id, _) in &image_ids {
                    if let Ok(entries) = std::fs::read_dir(&src_dir) {
                        for entry in entries.flatten() {
                            let fname = entry.file_name().to_string_lossy().to_string();
                            if fname == *img_id || fname.starts_with(&format!("{img_id}.")) {
                                let _ = std::fs::copy(entry.path(), dst_dir.join(&fname));
                            }
                        }
                    }
                }
            }
        }

        // Prefer Level-1 native JSONL clone/truncation ONLY when forking inside the same cwd from an
        // idle source session at a clean turn boundary (never while running or mid-tool-call);
        // otherwise fall back to `<yi-fork-context>` digest so forked tool logs stay 100% valid.
        let fork_user_turns = events
            .iter()
            .filter(|e| matches!(e.body, EventBody::UserMessage { .. }))
            .count();
        let src_busy = matches!(
            src.status,
            SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting
        ) || !src.background_tasks.is_empty();
        let clean_turn_boundary = if through_seq.is_none() {
            true
        } else {
            let mut open_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut saw_reply_since_user = false;
            for ev in &events {
                match &ev.body {
                    EventBody::UserMessage { .. } => {
                        open_tools.clear();
                        saw_reply_since_user = false;
                    }
                    EventBody::ToolCall { id: tid, .. } => {
                        open_tools.insert(tid.clone());
                    }
                    EventBody::ToolResult { id: tid, .. } => {
                        open_tools.remove(tid);
                    }
                    EventBody::AssistantText { .. } | EventBody::TurnEnd { .. } => {
                        saw_reply_since_user = true;
                    }
                    _ => {}
                }
            }
            saw_reply_since_user && open_tools.is_empty()
        };
        let native_ext_id = if !worktree && !src_busy && clean_turn_boundary {
            clone_truncated_native_history(self, &src, fork_user_turns)
        } else {
            None
        };

        let new_info = SessionInfo {
            id: new_id.clone(),
            tool: src.tool,
            mode: SessionMode::Structured,
            cwd: target_cwd,
            title: fork_title,
            title_auto: false,
            status: SessionStatus::Exited,
            external_id: native_ext_id.clone(),
            created_at: now,
            updated_at: now,
            last_process_error_at: None,
            last_seq: bodies.len() as i64,
            pending_permissions: 0,
            usage: Usage::default(),
            model: src.model.clone(),
            command: None,
            context_percent: None,
            permission_mode: src.permission_mode.clone(),
            effort: src.effort.clone(),
            model_config_options: src.model_config_options.clone(),
            model_config_pending: false,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: None,
            workspace_dir: None,
            side_chat: false,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: false,
            browser_use: false,
            pending: None,
            turn: None,
            bot: None,
            client_mcp: src.client_mcp.clone(),
            append_system_prompt: src.append_system_prompt.clone(),
            account_id: src.account_id.clone(),
            account_label: src.account_label.clone(),
            checkpoints: vec![],
            review: None,
            worktree: new_worktree,
            browser: None,
        };

        let last_seq = self.store.save_session_with_events(&new_info, &bodies, now)?;
        let mut saved_info = new_info;
        saved_info.last_seq = last_seq;
        let _ = self.store.save_session(&saved_info);

        let digest = if native_ext_id.is_some() {
            None
        } else {
            build_context_digest(
                "yi-fork-context",
                &format!(
                    "This session was forked from session \"{}\" (sessionId={}). The history below summarizes the conversation up to the fork point; you may also call yi_call({{\"action\":\"session.read\",\"args\":{{\"sessionId\":\"{}\"}}}}) from yi_console if you need verbatim earlier context.",
                    src.title, id, id
                ),
                &events,
            )
        };

        let rt = Arc::new(new_rt(saved_info.clone()));
        rt.turn.lock().unwrap().pending_handoff = digest;
        self.sessions.lock().unwrap().insert(new_id.clone(), rt);
        // Grant read access to the original session so the forked AI can inspect full details via yi_console.
        let _ = crate::session_mcp::grant(self, &new_id, id);
        self.broadcast_updated(&saved_info);
        Ok(saved_info)
    }

    /// Clean up workspace-shared bottom terminals bound to a worktree directory when that worktree is removed.
    pub fn delete_workspace_terminals(&self, dir_path: &str) -> usize {
        let expanded = crate::paths::expand(dir_path).to_string_lossy().into_owned();
        let target = norm_cwd(&expanded);
        if target.is_empty() {
            return 0;
        }
        let snapshot: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let doomed: Vec<String> = snapshot
            .into_iter()
            .filter_map(|rt| {
                let i = rt.info.lock().unwrap();
                let ws = i.workspace_dir.as_deref()?;
                let ws_exp = crate::paths::expand(ws).to_string_lossy().into_owned();
                let nws = norm_cwd(&ws_exp);
                (nws == target || nws.starts_with(&format!("{target}/"))).then(|| i.id.clone())
            })
            .collect();
        let count = doomed.len();
        for sid in doomed {
            let _ = self.delete(&sid);
        }
        count
    }
}
