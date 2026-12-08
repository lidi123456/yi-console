//! `yi_notes` Client MCP server: 2-tool progressive disclosure (`notes_guide` + `notes_call`)
//! allowing AI tools on any connected host (local, SSH, relay) to read and update the desktop's unified notes vault.

use crate::engine::Engine;
use crate::markdown::{
    apply_properties, detect_secret, split_frontmatter, toggle_check_at_line,
    toggle_check_by_text, validate_property_keys,
};
use crate::store::now_ms;
use crate::types::{NotesSettings, PendingWrite, VaultConfig};
use crate::vault::{
    ensure_markdown_path, normalize_folder, read_image_asset, resolve_in_vault, sanitize_filename,
};
use anyhow::Result;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use yi_proto::ClientMcp;

pub const NOTES_SERVER: &str = "yi_notes";
/// Safety cap for images returned via MCP content blocks (6 MiB raw -> ~8 MiB base64).
const MAX_MCP_ASSET_BYTES: usize = 6 * 1024 * 1024;

/// Build the `ClientMcp` registration spec passed in `session.create` / `session.setClientMcp`.
pub fn client_mcp_spec(client_id: &str, settings: &NotesSettings) -> ClientMcp {
    let readonly = settings.write_policy == "readonly";
    let tools = vec![
        json!({
            "name": "notes_guide",
            "description": "Discover available yi_notes actions and schemas for reading/writing the user's unified local Markdown notes vault (Obsidian-compatible).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "description": "Optional action name (e.g. 'list', 'get', 'get_asset', 'search', 'create', 'patch_text', 'update', 'append', 'toggle_check', 'daily', 'link_session') for detailed arguments."
                    }
                }
            }
        }),
        json!({
            "name": "notes_call",
            "description": if readonly {
                "Execute a read-only yi_notes action (vaults, list, get, get_asset, search, daily). Call notes_guide first if unsure of parameters."
            } else {
                "Execute a yi_notes action (read: vaults/list/get/get_asset/search/daily; write: create/patch_text/update/append/toggle_check/link_session/delete/undo). Prefer patch_text for surgical edits to existing notes. Call notes_guide first if unsure."
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "Action name, e.g. 'list', 'get', 'get_asset', 'search', 'create', 'append', 'toggle_check'." },
                    "args": { "type": "object", "description": "Arguments for the action." }
                },
                "required": ["action"]
            }
        }),
    ];

    let mut offline = BTreeMap::new();
    offline.insert(
        "notes_guide".into(),
        "Desktop Yi Console is currently offline, so the unified Notes vault cannot be reached right now.".into(),
    );
    offline.insert(
        "notes_call".into(),
        "Desktop Yi Console is currently offline, so the unified Notes vault cannot be read or modified right now.".into(),
    );

    ClientMcp {
        name: NOTES_SERVER.into(),
        client_id: client_id.into(),
        tools,
        offline,
    }
}

fn ok_text(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
}

fn err_text(text: impl Into<String>) -> Value {
    json!({
        "content": [{ "type": "text", "text": text.into() }],
        "isError": true,
    })
}

fn guide_text(action: Option<&str>, readonly: bool) -> String {
    if let Some(a) = action.map(str::trim).filter(|s| !s.is_empty()) {
        return match a {
            "vaults" => "notes_call({ action: \"vaults\" }) -> Lists registered vaults (id, name, rootPath, isObsidian).".into(),
            "list" => "notes_call({ action: \"list\", args: { vaultId?, folder?, status?, tag?, project?, todosOnly? } }) -> Lists note metadata, folders, tags, and task counts.".into(),
            "get" => "notes_call({ action: \"get\", args: { vaultId?, path, includeBacklinks?: true, followLinksDepth?: 0|1 } }) -> Reads full Markdown, YAML properties, outline, wikilinks, backlinks, embedded local image paths (attachments), and optionally linked note summaries.".into(),
            "get_asset" => "notes_call({ action: \"get_asset\", args: { vaultId?, notePath?, relPath } }) -> Reads an embedded local image or whiteboard attachment (.png/.jpg/.jpeg/.gif/.webp, <= 6 MiB) inside the vault and returns an MCP image block for visual inspection.".into(),
            "search" => "notes_call({ action: \"search\", args: { vaultId?, query, limit?: 20 } }) -> Weighted CJK + ASCII search across titles, tags, properties, and content.".into(),
            "daily" => "notes_call({ action: \"daily\", args: { vaultId?, date?: \"YYYY-MM-DD\" } }) -> Opens or creates the daily note.".into(),
            "create" if !readonly => "notes_call({ action: \"create\", args: { vaultId?, folder?, title, body?, properties?: { status?, priority?, project?, tags? }, linkCurrentSession?: true } }) -> Creates a Markdown note and returns its path and undoId.".into(),
            "patch_text" if !readonly => "notes_call({ action: \"patch_text\", args: { vaultId?, path, edits?: [{ oldText, newText }], oldText?, newText?, startLine?, endLine?, replacement?, summary? } }) -> Applies surgical text or line-range edits to an existing note without rewriting unrelated sections.".into(),
            "update" if !readonly => "notes_call({ action: \"update\", args: { vaultId?, path, raw?, body?, properties?, replaceProperties?: false } }) -> Updates note body and/or YAML frontmatter losslessly.".into(),
            "append" if !readonly => "notes_call({ action: \"append\", args: { vaultId?, path, text, heading? } }) -> Appends Markdown text to the end of a note (or under an optional heading).".into(),
            "toggle_check" if !readonly => "notes_call({ action: \"toggle_check\", args: { vaultId?, path, line?: 12, matchText?: \"substring\", checked: true } }) -> Checks or unchecks a Markdown task item by 1-based line number or matching text.".into(),
            "link_session" if !readonly => "notes_call({ action: \"link_session\", args: { vaultId?, path, role? } }) -> Links the current AI session to a note in sidecar metadata (never pollutes .md files).".into(),
            "delete" if !readonly => "notes_call({ action: \"delete\", args: { vaultId?, path } }) -> Soft-deletes a note into .trash/ with undo support.".into(),
            "undo" if !readonly => "notes_call({ action: \"undo\", args: { undoId } }) -> Reverts a previous note write if unmodified since.".into(),
            _ => format!("Unknown or disabled action: {a}"),
        };
    }

    let mut s = String::from(
        "yi_notes gives access to the user's unified local Markdown/Obsidian notes vault.\n\
         Read actions:\n\
         - vaults: list registered vaults\n\
         - list: list notes by folder/status/tag/project/todosOnly\n\
         - get: read a note (supports includeBacklinks and followLinksDepth: 1; lists embedded local images in attachments)\n\
         - get_asset: visually read an embedded local image or whiteboard attachment (.png/.jpg/.jpeg/.gif/.webp, <= 6 MiB)\n\
         - search: full-text CJK/ASCII search across notes\n\
         - daily: open or create today's daily note\n",
    );
    if readonly {
        s.push_str("\nWrite actions are currently disabled (read-only mode or plan/review session).\n");
    } else {
        s.push_str(
            "\nWrite actions (secrets are blocked; writes record undo snapshots or queue for confirmation):\n\
             - create: create a new note (human-readable .md filename)\n\
             - patch_text: surgical exact-text or line-range edits (preferred for editing existing notes)\n\
             - update: update note body and/or YAML frontmatter losslessly\n\
             - append: append a Markdown section/paragraph\n\
             - toggle_check: toggle a `- [ ]` checkbox by line or matchText\n\
             - link_session: associate the current session with a note (sidecar only)\n\
             - delete: soft-delete to .trash/\n\
             - undo: revert by undoId\n",
        );
    }
    s
}

pub async fn handle_client_mcp(engine: &Arc<Engine>, host: &str, params: Value) -> Result<Value> {
    let sid = params["sessionId"].as_str().unwrap_or("");
    let has_hint = params.get("permissionMode").is_some() || params.get("readOnlyReview").is_some();
    if !sid.is_empty()
        && !has_hint
        && engine.session_write_policy(host, sid).is_none()
        && !engine.has_observed_session(host, sid)
        && engine.hub.connected(host)
    {
        let _ = engine.sync_host_sessions(host).await;
    }
    let eng = engine.clone();
    let host_owned = host.to_string();
    tokio::task::spawn_blocking(move || handle_sync(&eng, &host_owned, params)).await?
}

fn handle_sync(engine: &Engine, host: &str, params: Value) -> Result<Value> {
    let sid = params["sessionId"].as_str().unwrap_or("");
    let tool = params["tool"].as_str().unwrap_or("");
    let arguments = &params["arguments"];
    let mut settings = match engine.store.get_settings() {
        Ok(s) => s,
        Err(e) => return Ok(err_text(format!("{e:#}"))),
    };
    let session_policy = engine.session_write_policy(host, sid);
    let hint_perm = params["permissionMode"].as_str();
    let hint_review = params["readOnlyReview"].as_bool();
    let session_ro = engine.session_is_readonly(host, sid, hint_perm, hint_review);
    if let Some(ref pol) = session_policy {
        settings.write_policy = pol.clone();
    }
    // An explicit per-session policy ("confirm" or "direct", e.g. Notes AI side chat) permits note edits even when
    // the session runs in `plan` permission mode for safe read-only repository inspection.
    let readonly = !settings.mcp_enabled
        || settings.write_policy == "readonly"
        || (session_policy.is_none() && session_ro);

    if !settings.mcp_enabled {
        return Ok(err_text("yi_notes MCP is disabled in Notes settings."));
    }

    match tool {
        "notes_guide" => {
            let act = arguments["action"].as_str();
            Ok(ok_text(guide_text(act, readonly)))
        }
        "notes_call" => {
            let action = arguments["action"].as_str().unwrap_or("").trim();
            let args = arguments
                .get("args")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            match dispatch_action(engine, host, sid, &settings, readonly, action, args) {
                Ok(v) => Ok(v),
                Err(e) => Ok(err_text(format!("{e:#}"))),
            }
        }
        other => Ok(err_text(format!("Unknown yi_notes tool: {other}"))),
    }
}

fn dispatch_action(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    readonly: bool,
    action: &str,
    args: Value,
) -> Result<Value> {
    match action {
        "vaults" => {
            let vaults = engine.store.list_vaults()?;
            Ok(ok_text(serde_json::to_string_pretty(&vaults)?))
        }
        "list" => match engine.cmd_list(&args) {
            Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
            Err(e) => Ok(err_text(format!("{e:#}"))),
        },
        "get" => match engine.cmd_get(&args) {
            Ok(mut v) => {
                let vault = engine.resolve_vault(args["vaultId"].as_str())?;
                let follow = args["followLinksDepth"].as_u64().unwrap_or(0);
                if follow >= 1 {
                    if let Ok(outlinks) = serde_json::from_value::<Vec<crate::types::OutlinkRef>>(v["outlinks"].clone()) {
                        let linked = engine.read_linked_note_summaries(&vault, &outlinks);
                        v["linkedNotes"] = Value::Array(linked);
                    }
                }
                if args["includeBacklinks"].as_bool() == Some(false) {
                    v["backlinks"] = json!([]);
                }
                if let Some(body_str) = v["body"].as_str() {
                    let attachments = crate::markdown::parse_image_refs(body_str);
                    if !attachments.is_empty() {
                        let note_path = v["meta"]["path"].as_str().unwrap_or("");
                        v["attachmentsHint"] = json!(format!(
                            "This note embeds {} local image(s). Call notes_call({{ action: \"get_asset\", args: {{ vaultId: {:?}, notePath: {:?}, relPath: \"<path>\" }} }}) if you need to inspect any of them visually.",
                            attachments.len(),
                            vault.id,
                            note_path
                        ));
                        v["attachments"] = json!(attachments);
                    }
                }
                Ok(ok_text(serde_json::to_string_pretty(&v)?))
            }
            Err(e) => Ok(err_text(format!("{e:#}"))),
        },
        "get_asset" => {
            let vault = engine.resolve_vault(args["vaultId"].as_str())?;
            let rel_path = args["relPath"]
                .as_str()
                .or_else(|| args["path"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(rel) = rel_path else {
                return Ok(err_text("Missing required 'relPath' argument."));
            };
            let note_path = args["notePath"].as_str().filter(|s| !s.trim().is_empty());
            match read_image_asset(&vault, note_path, rel) {
                Ok((bytes, mime)) => {
                    if bytes.len() > MAX_MCP_ASSET_BYTES {
                        return Ok(err_text(format!(
                            "Image asset '{rel}' is {} bytes, exceeding the {} MiB MCP transfer limit.",
                            bytes.len(),
                            MAX_MCP_ASSET_BYTES / (1024 * 1024)
                        )));
                    }
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    Ok(json!({
                        "content": [
                            {
                                "type": "text",
                                "text": format!("Note image attachment: {rel} ({mime}, {} bytes)", bytes.len())
                            },
                            {
                                "type": "image",
                                "data": b64,
                                "mimeType": mime
                            }
                        ],
                        "isError": false
                    }))
                }
                Err(e) => Ok(err_text(format!("{e:#}"))),
            }
        }
        "search" => match engine.cmd_search(&args) {
            Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
            Err(e) => Ok(err_text(format!("{e:#}"))),
        },
        "daily" => {
            let vault = engine.resolve_vault(args["vaultId"].as_str())?;
            let date_raw = args["date"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
            let stem = sanitize_filename(&date_raw);
            let folder = normalize_folder(&vault.daily_folder).unwrap_or_else(|_| "Daily".into());
            let rel = if folder.is_empty() {
                format!("{stem}.md")
            } else {
                format!("{folder}/{stem}.md")
            };
            let full = resolve_in_vault(Path::new(&vault.root_path), &rel, false)?;
            if full.is_file() {
                match engine.cmd_get(&json!({ "vaultId": vault.id, "path": rel })) {
                    Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
                    Err(e) => Ok(err_text(format!("{e:#}"))),
                }
            } else if readonly {
                Ok(err_text(format!("Daily note '{rel}' does not exist yet (read-only mode).")))
            } else if settings.write_policy == "confirm" {
                let body = format!("# {stem}\n\n## Today\n\n- [ ] \n\n## Notes\n\n");
                let mut props = Map::new();
                props.insert("tags".into(), json!(["daily"]));
                let proposed = apply_properties(&body, &props, false);
                let pid = format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                let summary = format!("Create daily note '{stem}'");
                engine.queue_pending_write(PendingWrite {
                    pending_id: pid.clone(),
                    vault_id: vault.id.clone(),
                    op: "create".into(),
                    rel_path: rel.clone(),
                    proposed_raw: Some(proposed),
                    base_etag: None,
                    summary: summary.clone(),
                    host_id: host.into(),
                    session_id: sid.into(),
                    created_at: now_ms(),
                })?;
                engine.emit_activity(host, sid, "pending_write", &vault.id, &rel, &stem, &summary, None, Some(&pid));
                Ok(ok_text(json!({ "pendingId": pid, "status": "pending_confirmation", "path": rel }).to_string()))
            } else {
                match engine.cmd_daily(&args) {
                    Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
                    Err(e) => Ok(err_text(format!("{e:#}"))),
                }
            }
        }

        // ---- Mutating actions ----
        "create" | "patch_text" | "update" | "append" | "toggle_check" | "link_session" | "delete" | "undo" => {
            if readonly {
                return Ok(err_text(
                    "Write actions are disabled (Notes writePolicy is readonly, or this session is in plan/review mode).",
                ));
            }
            let actor = format!("ai:{host}:{sid}");
            match action {
                "link_session" => {
                    let mut p = args;
                    p["hostId"] = json!(host);
                    p["sessionId"] = json!(sid);
                    match engine.cmd_links_add(&p) {
                        Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
                        Err(e) => Ok(err_text(format!("{e:#}"))),
                    }
                }
                "undo" => match engine.cmd_undo(&args) {
                    Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
                    Err(e) => Ok(err_text(format!("{e:#}"))),
                },
                "create" => handle_ai_create(engine, host, sid, settings, &actor, args),
                "patch_text" => handle_ai_patch_text(engine, host, sid, settings, &actor, args),
                "update" => handle_ai_update(engine, host, sid, settings, &actor, args),
                "append" => handle_ai_append(engine, host, sid, settings, &actor, args),
                "toggle_check" => handle_ai_toggle_check(engine, host, sid, settings, &actor, args),
                "delete" => handle_ai_delete(engine, host, sid, settings, &actor, args),
                _ => Ok(err_text("Unsupported action")),
            }
        }
        other => Ok(err_text(format!(
            "Unknown yi_notes action '{other}'. Call notes_guide for available actions."
        ))),
    }
}

fn check_secret(text: &str) -> Result<(), Value> {
    if let Some(kind) = detect_secret(text) {
        return Err(err_text(format!(
            "Refused to write note: detected potential sensitive secret ({kind}). Never store credentials or tokens in notes."
        )));
    }
    Ok(())
}

fn find_staged_update(
    engine: &Engine,
    vault_id: &str,
    path: &str,
    host: &str,
    sid: &str,
) -> Result<Option<PendingWrite>> {
    Ok(engine
        .store
        .list_pending()?
        .into_iter()
        .find(|pw| {
            pw.vault_id == vault_id
                && pw.rel_path == path
                && pw.host_id == host
                && pw.session_id == sid
                && pw.op != "delete"
        }))
}

fn load_base_for_ai_edit(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    vault: &VaultConfig,
    path: &str,
) -> Result<(String, String)> {
    let (disk_raw, disk_etag) = engine.get_raw_file_with_etag(vault, path)?;
    if settings.write_policy == "confirm" {
        if let Some(pw) = find_staged_update(engine, &vault.id, path, host, sid)? {
            if let Some(staged) = pw.proposed_raw {
                return Ok((staged, pw.base_etag.unwrap_or(disk_etag)));
            }
        }
    }
    Ok((disk_raw, disk_etag))
}

fn handle_ai_create(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let title = args["title"].as_str().unwrap_or("Untitled");
    let body = args["body"].as_str().unwrap_or("");
    let raw_in = args["raw"].as_str();
    let mut proposed = raw_in
        .map(str::to_string)
        .unwrap_or_else(|| if body.is_empty() { format!("# {title}\n\n") } else { body.to_string() });
    if let Some(props) = args["properties"].as_object() {
        if !props.is_empty() {
            if let Err(msg) = validate_property_keys(props) {
                return Ok(err_text(msg));
            }
            proposed = apply_properties(&proposed, props, false);
        }
    }
    // Check secrets AFTER merging YAML properties so credentials hidden inside properties are caught too
    if let Err(e) = check_secret(&proposed) {
        return Ok(e);
    }
    if settings.write_policy == "confirm" {
        let vault = engine.resolve_vault(args["vaultId"].as_str())?;
        let folder = normalize_folder(args["folder"].as_str().unwrap_or(""))?;
        let stem = sanitize_filename(title);
        let rel = if folder.is_empty() {
            format!("{stem}.md")
        } else {
            format!("{folder}/{stem}.md")
        };
        let pid = format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let summary = format!("Create note '{title}'");
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op: "create".into(),
            rel_path: rel.clone(),
            proposed_raw: Some(proposed),
            base_etag: None,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            created_at: now_ms(),
        })?;
        engine.emit_activity(host, sid, "pending_write", &vault.id, &rel, title, &summary, None, Some(&pid));
        return Ok(ok_text(json!({ "pendingId": pid, "status": "pending_confirmation", "path": rel }).to_string()));
    }

    match engine.cmd_create(&args, actor) {
        Ok(v) => {
            let path = v["note"]["meta"]["path"].as_str().unwrap_or("");
            let vault_id = v["note"]["meta"]["vaultId"].as_str().unwrap_or("default");
            let note_title = v["note"]["meta"]["title"].as_str().unwrap_or(title);
            let undo_id = v["undoId"].as_str();
            if args["linkCurrentSession"].as_bool().unwrap_or(true) && !path.is_empty() && !sid.is_empty() {
                let _ = engine.cmd_links_add(&json!({
                    "vaultId": vault_id,
                    "path": path,
                    "hostId": host,
                    "sessionId": sid,
                    "role": "created",
                }));
            }
            engine.emit_activity(
                host,
                sid,
                "created",
                vault_id,
                path,
                note_title,
                &format!("Created note '{note_title}'"),
                undo_id,
                None,
            );
            Ok(ok_text(serde_json::to_string_pretty(&v)?))
        }
        Err(e) => Ok(err_text(format!("{e:#}"))),
    }
}

fn handle_ai_patch_text(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_markdown_path(args["path"].as_str().unwrap_or(""))?;
    let (base_raw, _) = load_base_for_ai_edit(engine, host, sid, settings, &vault, &path)?;

    let mut next = base_raw.clone();
    if let (Some(sl), Some(el)) = (args["startLine"].as_u64(), args["endLine"].as_u64()) {
        let rep = args["replacement"].as_str().unwrap_or("");
        if let Err(e) = check_secret(rep) {
            return Ok(e);
        }
        let eol = if next.contains("\r\n") { "\r\n" } else { "\n" };
        let trailing_nl = next.ends_with('\n');
        let mut lines: Vec<String> = next.lines().map(str::to_string).collect();
        let start = (sl as usize).saturating_sub(1);
        let end = (el as usize).min(lines.len());
        if sl == 0 || start > end || start >= lines.len() {
            return Ok(err_text(format!("Line range {sl}..{el} out of bounds (note has {} lines).", lines.len())));
        }
        let rep_lines: Vec<String> = if rep.is_empty() {
            vec![]
        } else {
            rep.lines().map(str::to_string).collect()
        };
        lines.splice(start..end, rep_lines);
        next = lines.join(eol);
        if trailing_nl {
            next.push_str(eol);
        }
    } else {
        let mut edits: Vec<(String, String)> = Vec::new();
        if let Some(arr) = args["edits"].as_array() {
            for item in arr {
                let old_s = item["oldText"].as_str().unwrap_or("");
                let new_s = item["newText"].as_str().unwrap_or("");
                if !old_s.is_empty() {
                    edits.push((old_s.to_string(), new_s.to_string()));
                }
            }
        } else if let Some(old_s) = args["oldText"].as_str() {
            let new_s = args["newText"].as_str().unwrap_or("");
            if !old_s.is_empty() {
                edits.push((old_s.to_string(), new_s.to_string()));
            }
        }
        if edits.is_empty() {
            return Ok(err_text("Provide 'edits: [{ oldText, newText }]', 'oldText'/'newText', or 'startLine'/'endLine'/'replacement'."));
        }
        for (idx, (old_s, new_s)) in edits.iter().enumerate() {
            if let Err(e) = check_secret(new_s) {
                return Ok(e);
            }
            // Normalize CRLF vs LF when matching so Windows/Unix line endings never break surgical edits
            let norm_target = if next.contains("\r\n") && !old_s.contains("\r\n") {
                old_s.replace('\n', "\r\n")
            } else {
                old_s.clone()
            };
            let norm_rep = if next.contains("\r\n") && !new_s.contains("\r\n") {
                new_s.replace('\n', "\r\n")
            } else {
                new_s.clone()
            };
            let matches = next.matches(&norm_target).count();
            if matches == 0 {
                return Ok(err_text(format!("Edit #{}: could not find target text in {path}. Read the note first with notes_call(action='get').", idx + 1)));
            }
            if matches > 1 {
                return Ok(err_text(format!("Edit #{}: target text matched {matches} times in {path}. Include more surrounding context.", idx + 1)));
            }
            next = next.replacen(&norm_target, &norm_rep, 1);
        }
    }

    let summary = args["summary"].as_str().map(str::to_string);
    let mut payload = json!({ "vaultId": vault.id, "path": path, "raw": next });
    if let Some(s) = summary {
        payload["summary"] = json!(s);
    }
    handle_ai_update(engine, host, sid, settings, actor, payload)
}

fn handle_ai_update(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_markdown_path(args["path"].as_str().unwrap_or(""))?;
    // In confirm mode, stack body/properties updates onto this session's active staged proposal
    let (base_raw, base_etag) = load_base_for_ai_edit(engine, host, sid, settings, &vault, &path)?;

    if let Some(props) = args["properties"].as_object() {
        if let Err(msg) = validate_property_keys(props) {
            return Ok(err_text(msg));
        }
    }

    let mut proposed = if let Some(r) = args["raw"].as_str() {
        r.to_string()
    } else if let Some(b) = args["body"].as_str() {
        let (yaml, _, _, eol) = split_frontmatter(&base_raw);
        match yaml {
            Some(y) => format!("---{eol}{y}---{eol}{b}"),
            None => b.to_string(),
        }
    } else {
        base_raw.clone()
    };
    if let Some(props) = args["properties"].as_object() {
        proposed = apply_properties(&proposed, props, args["replaceProperties"].as_bool().unwrap_or(false));
    }
    // Check secrets AFTER merging YAML properties so secrets in properties cannot bypass the guard
    if let Err(e) = check_secret(&proposed) {
        return Ok(e);
    }

    if settings.write_policy == "confirm" {
        // Replace any earlier non-delete pending proposal from the same (host, session) on this note
        let existing = find_staged_update(engine, &vault.id, &path, host, sid)?;
        let pid = existing
            .as_ref()
            .map(|pw| pw.pending_id.clone())
            .unwrap_or_else(|| format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]));
        let title = engine
            .parse_meta_for_path(&vault, &path)
            .map(|m| m.title)
            .unwrap_or_else(|| path.clone());
        let summary = args["summary"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Update note '{title}'"));
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op: "update".into(),
            rel_path: path.clone(),
            proposed_raw: Some(proposed),
            base_etag: Some(base_etag),
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            created_at: now_ms(),
        })?;
        engine.emit_activity(host, sid, "pending_write", &vault.id, &path, &title, &summary, None, Some(&pid));
        return Ok(ok_text(json!({ "pendingId": pid, "status": "pending_confirmation", "path": path }).to_string()));
    }

    match engine.cmd_save(&args, actor) {
        Ok(v) => {
            let title = v["note"]["meta"]["title"].as_str().unwrap_or(&path);
            let undo_id = v["undoId"].as_str();
            engine.emit_activity(
                host,
                sid,
                "updated",
                &vault.id,
                &path,
                title,
                &format!("Updated note '{title}'"),
                undo_id,
                None,
            );
            Ok(ok_text(serde_json::to_string_pretty(&v)?))
        }
        Err(e) => Ok(err_text(format!("{e:#}"))),
    }
}

fn handle_ai_append(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let text = args["text"].as_str().unwrap_or("");
    if text.trim().is_empty() {
        return Ok(err_text("Missing non-empty 'text' parameter."));
    }
    if let Err(e) = check_secret(text) {
        return Ok(e);
    }
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_markdown_path(args["path"].as_str().unwrap_or(""))?;
    let (cur, _) = load_base_for_ai_edit(engine, host, sid, settings, &vault, &path)?;
    let eol = if cur.contains("\r\n") { "\r\n" } else { "\n" };
    let mut next = cur;
    if !next.ends_with('\n') && !next.is_empty() {
        next.push_str(eol);
    }
    if let Some(heading) = args["heading"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        next.push_str(eol);
        if !heading.starts_with('#') {
            next.push_str("## ");
        }
        next.push_str(heading);
        next.push_str(eol);
        next.push_str(eol);
    } else if !next.is_empty() {
        next.push_str(eol);
    }
    next.push_str(text);
    if !next.ends_with('\n') {
        next.push_str(eol);
    }
    handle_ai_update(
        engine,
        host,
        sid,
        settings,
        actor,
        json!({ "vaultId": vault.id, "path": path, "raw": next }),
    )
}

fn handle_ai_toggle_check(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_markdown_path(args["path"].as_str().unwrap_or(""))?;
    let checked = args["checked"].as_bool().unwrap_or(true);
    let (cur, _) = load_base_for_ai_edit(engine, host, sid, settings, &vault, &path)?;

    let updated = if let Some(line) = args["line"].as_u64() {
        toggle_check_at_line(&cur, line as usize, checked)
    } else if let Some(mt) = args["matchText"].as_str() {
        toggle_check_by_text(&cur, mt, checked).map(|(s, _)| s)
    } else {
        None
    };

    let Some(next) = updated else {
        return Ok(err_text("Could not find a matching checkbox line."));
    };
    handle_ai_update(
        engine,
        host,
        sid,
        settings,
        actor,
        json!({ "vaultId": vault.id, "path": path, "raw": next }),
    )
}

fn handle_ai_delete(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_markdown_path(args["path"].as_str().unwrap_or(""))?;
    if path == ".trash" || path.starts_with(".trash/") {
        return Ok(err_text(
            "AI sessions cannot permanently delete notes inside .trash/.",
        ));
    }
    let (_, disk_etag) = engine.get_raw_file_with_etag(&vault, &path)?;
    let title = engine
        .parse_meta_for_path(&vault, &path)
        .map(|m| m.title)
        .unwrap_or_else(|| path.clone());
    if settings.write_policy == "confirm" {
        let pid = format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let summary = format!("Move note '{title}' to trash");
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op: "delete".into(),
            rel_path: path.clone(),
            proposed_raw: None,
            base_etag: Some(disk_etag),
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            created_at: now_ms(),
        })?;
        engine.emit_activity(host, sid, "pending_write", &vault.id, &path, &title, &summary, None, Some(&pid));
        return Ok(ok_text(json!({ "pendingId": pid, "status": "pending_confirmation", "path": path }).to_string()));
    }
    match engine.cmd_delete(&json!({ "vaultId": vault.id, "path": path }), actor) {
        Ok(v) => {
            let undo_id = v["undoId"].as_str();
            engine.emit_activity(
                host,
                sid,
                "deleted",
                &vault.id,
                &path,
                &title,
                &format!("Moved note '{title}' to trash"),
                undo_id,
                None,
            );
            Ok(ok_text(serde_json::to_string_pretty(&v)?))
        }
        Err(e) => Ok(err_text(format!("{e:#}"))),
    }
}
