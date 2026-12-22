//! `yi_notes` Client MCP server: 2-tool progressive disclosure (`notes_guide` + `notes_call`)
//! allowing AI tools on any connected host (local, SSH, relay) to read and update the desktop's unified notes vault.

use crate::board;
use crate::engine::Engine;
use crate::markdown::{
    apply_properties, detect_secret, split_frontmatter, toggle_check_at_line,
    toggle_check_by_text, validate_property_keys,
};
use crate::store::now_ms;
use crate::types::{NotesSettings, PendingWrite, VaultConfig};
use crate::vault::{
    allocate_board_rel_path, ensure_markdown_path, normalize_folder, read_image_asset,
    resolve_existing_image_asset, resolve_in_vault, sanitize_filename,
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
                        "description": "Optional action name (e.g. 'list', 'get', 'get_asset', 'get_board', 'search', 'create', 'patch_text', 'patch_board', 'create_board', 'update', 'append', 'toggle_check', 'daily', 'link_session') for detailed arguments."
                    }
                }
            }
        }),
        json!({
            "name": "notes_call",
            "description": if readonly {
                "Execute a read-only yi_notes action (vaults, list, get, get_asset, get_board, search, daily). Call notes_guide first if unsure of parameters."
            } else {
                "Execute a yi_notes action (read: vaults/list/get/get_asset/get_board/search/daily; write: create/patch_text/patch_board/create_board/update/append/toggle_check/link_session/delete/undo). Prefer patch_text for notes and patch_board for .excalidraw.png whiteboards. Call notes_guide first if unsure."
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "Action name, e.g. 'list', 'get', 'get_asset', 'get_board', 'patch_board', 'create_board', 'search', 'create', 'patch_text'." },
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
            "get_board" => "notes_call({ action: \"get_board\", args: { vaultId?, notePath?, relPath } }) -> Decodes an embedded .excalidraw.png whiteboard and returns its compact editable topology (nodes with id/type/label/x/y/w/h, bound arrows with id/from/to/label, standalone texts, bounds, theme) for inspection or patch_board.".into(),
            "patch_board" if !readonly => "notes_call({ action: \"patch_board\", args: { vaultId?, notePath?, relPath, ops?: [{ op: \"update_label\", id, text } | { op: \"add_node\", id?, type?: \"rectangle\"|\"diamond\"|\"ellipse\", label, near?: { id, side: \"right\"|\"left\"|\"bottom\"|\"top\", gap? }, x?, y?, w?, h?, strokeColor?, backgroundColor? } | { op: \"add_arrow\", from, to, label?, dashed? } | { op: \"update_style\", id, strokeColor?, backgroundColor?, strokeStyle?, strokeWidth? } | { op: \"move\", id, dx?, dy?, x?, y? } | { op: \"delete\", id }], replaceMermaid?: \"...\", summary? } }) -> Surgically edits an existing .excalidraw.png whiteboard while preserving all untouched manual layout, re-rendering its PNG preview and recording a binary undo snapshot.".into(),
            "create_board" if !readonly => "notes_call({ action: \"create_board\", args: { vaultId?, notePath?, mermaid?: \"...\", nodes?: [{ id, type?, label, x?, y?, w?, h? }], arrows?: [{ from, to, label?, dashed? }], filename?, alt?, heading?, insertAfter?, theme?: \"light\"|\"dark\", summary? } }) -> Creates a new draggable .excalidraw.png whiteboard from Mermaid or structured nodes/arrows, optionally inserting it into notePath.".into(),
            "search" => "notes_call({ action: \"search\", args: { vaultId?, query, limit?: 20 } }) -> Weighted CJK + ASCII search across titles, tags, properties, and content.".into(),
            "daily" => if readonly {
                "notes_call({ action: \"daily\", args: { vaultId?, date?: \"YYYY-MM-DD\" } }) -> Opens an existing daily note (in read-only mode, returns an error if the daily note does not exist yet).".into()
            } else {
                "notes_call({ action: \"daily\", args: { vaultId?, date?: \"YYYY-MM-DD\" } }) -> Opens an existing daily note or creates it if missing (queues for confirmation when writePolicy is confirm).".into()
            },
            "create" if !readonly => "notes_call({ action: \"create\", args: { vaultId?, folder?, title, body?, properties?: { status?, priority?, project?, tags? }, linkCurrentSession?: true } }) -> Creates a Markdown note and returns its path and undoId.".into(),
            "patch_text" if !readonly => "notes_call({ action: \"patch_text\", args: { vaultId?, path, edits?: [{ oldText, newText }], oldText?, newText?, startLine?, endLine?, replacement?, summary? } }) -> Applies surgical edits using ONE of three modes: (1) line range `startLine`+`endLine`+`replacement`, (2) batch `edits: [{ oldText, newText }]`, or (3) single `oldText`+`newText` (`oldText` must match uniquely).".into(),
            "update" if !readonly => "notes_call({ action: \"update\", args: { vaultId?, path, raw?, body?, properties?, replaceProperties?: false } }) -> Updates note content and/or YAML frontmatter. `raw` replaces the entire file (including frontmatter) and takes precedence over `body`; `body` replaces Markdown body while preserving existing frontmatter; `properties` is then merged (or replaced when `replaceProperties: true`).".into(),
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
         - get_board: inspect editable nodes/arrows/texts topology inside an .excalidraw.png whiteboard\n\
         - search: full-text CJK/ASCII search across notes\n\
         - daily: open today's (or date's) daily note (also creates it when writable; errors if missing in read-only mode)\n",
    );
    if readonly {
        s.push_str("\nWrite actions are currently disabled (read-only mode or plan/review session).\n");
    } else {
        s.push_str(
            "\nWrite actions (secrets are blocked; writes record undo snapshots or queue for confirmation):\n\
             - create: create a new note (human-readable .md filename)\n\
             - patch_text: surgical exact-text or line-range edits (preferred for editing existing notes)\n\
             - patch_board: surgically edit an existing .excalidraw.png whiteboard while keeping manual layout\n\
             - create_board: render Mermaid or structured nodes/arrows into a new draggable .excalidraw.png whiteboard\n\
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
    let tool = params["tool"].as_str().unwrap_or("");
    let action = params["arguments"]["action"].as_str().unwrap_or("").trim();
    if tool == "notes_call" && matches!(action, "patch_board" | "create_board") {
        let args = params["arguments"]
            .get("args")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        return handle_async_board_write(engine, host, sid, &params, action, args).await;
    }

    let eng = engine.clone();
    let host_owned = host.to_string();
    tokio::task::spawn_blocking(move || handle_sync(&eng, &host_owned, params)).await?
}

fn resolve_policy(engine: &Engine, host: &str, sid: &str, params: &Value) -> Result<(NotesSettings, bool)> {
    let mut settings = engine.store.get_settings()?;
    let session_policy = engine.session_write_policy(host, sid);
    let hint_perm = params["permissionMode"].as_str();
    let hint_review = params["readOnlyReview"].as_bool();
    let session_ro = engine.session_is_readonly(host, sid, hint_perm, hint_review);
    if let Some(ref pol) = session_policy {
        settings.write_policy = pol.clone();
    }
    let readonly = !settings.mcp_enabled
        || settings.write_policy == "readonly"
        || (session_policy.is_none() && session_ro);
    Ok((settings, readonly))
}

async fn handle_async_board_write(
    engine: &Arc<Engine>,
    host: &str,
    sid: &str,
    params: &Value,
    action: &str,
    args: Value,
) -> Result<Value> {
    let (settings, readonly) = match resolve_policy(engine, host, sid, params) {
        Ok(v) => v,
        Err(e) => return Ok(err_text(format!("{e:#}"))),
    };
    if !settings.mcp_enabled {
        return Ok(err_text("yi_notes MCP is disabled in Notes settings."));
    }
    if readonly {
        return Ok(err_text(
            "Write actions are disabled (Notes writePolicy is readonly, or this session is in plan/review mode).",
        ));
    }
    let secret_text = board::collect_board_text_for_secret_check(&args);
    if let Err(e) = check_secret(&secret_text) {
        return Ok(e);
    }

    let actor = format!("ai:{host}:{sid}");
    let res = match action {
        "patch_board" => handle_ai_patch_board(engine, host, sid, &settings, &actor, args).await,
        "create_board" => handle_ai_create_board(engine, host, sid, &settings, &actor, args).await,
        _ => Ok(err_text("Unsupported board action")),
    };
    match res {
        Ok(v) => Ok(v),
        Err(e) => Ok(err_text(format!("{e:#}"))),
    }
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
                        let boards: Vec<&String> = attachments
                            .iter()
                            .filter(|p| board::is_excalidraw_path(p))
                            .collect();
                        let mut hint = format!(
                            "This note embeds {} local image(s). Call notes_call({{ action: \"get_asset\", args: {{ vaultId: {:?}, notePath: {:?}, relPath: \"<path>\" }} }}) to inspect visually.",
                            attachments.len(),
                            vault.id,
                            note_path
                        );
                        if !boards.is_empty() {
                            hint.push_str(&format!(
                                " {} of them are editable Excalidraw whiteboards (.excalidraw.png): call notes_call({{ action: \"get_board\", args: {{ vaultId: {:?}, notePath: {:?}, relPath: \"<path>\" }} }}) to read editable nodes/arrows and \"patch_board\" to edit while preserving manual layout.",
                                boards.len(),
                                vault.id,
                                note_path
                            ));
                        }
                        v["attachmentsHint"] = json!(hint);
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
        "get_board" => {
            let vault = engine.resolve_vault(args["vaultId"].as_str())?;
            let rel_path = args["relPath"]
                .as_str()
                .or_else(|| args["path"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(rel) = rel_path else {
                return Ok(err_text("Missing required 'relPath' argument."));
            };
            if !board::is_excalidraw_path(rel) {
                return Ok(err_text(format!(
                    "'{rel}' is not an .excalidraw.png whiteboard. Use get_asset for regular images."
                )));
            }
            let note_path = args["notePath"].as_str().filter(|s| !s.trim().is_empty());
            match resolve_existing_image_asset(&vault, note_path, rel) {
                Ok((canonical_rel, _, bytes, _)) => match board::decode_excalidraw_png(&bytes) {
                    Ok(scene) => {
                        let mut summary = board::summarize_board_scene(&scene);
                        if let Some(obj) = summary.as_object_mut() {
                            obj.insert("vaultId".into(), json!(vault.id));
                            obj.insert("relPath".into(), json!(canonical_rel));
                            obj.insert("bytes".into(), json!(bytes.len()));
                            obj.insert(
                                "lockedByEditor".into(),
                                json!(engine.is_board_locked(&vault.id, &canonical_rel)),
                            );
                        }
                        Ok(ok_text(serde_json::to_string_pretty(&summary)?))
                    }
                    Err(e) => Ok(err_text(format!("{e:#}"))),
                },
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
                    asset_rel_path: None,
                    proposed_asset_base64: None,
                    base_asset_sha256: None,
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
                && !matches!(pw.op.as_str(), "delete" | "patch_board")
        }))
}

fn find_staged_board_patch(
    engine: &Engine,
    vault_id: &str,
    asset_rel: &str,
    host: &str,
    sid: &str,
) -> Result<Option<PendingWrite>> {
    Ok(engine
        .store
        .list_pending()?
        .into_iter()
        .find(|pw| {
            pw.vault_id == vault_id
                && pw.op == "patch_board"
                && pw.asset_rel_path.as_deref() == Some(asset_rel)
                && pw.host_id == host
                && pw.session_id == sid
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
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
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
        // Replace any earlier non-delete pending proposal from the same (host, session) on this note,
        // preserving an existing staged `create_board` asset when stacking follow-up text edits.
        let existing = find_staged_update(engine, &vault.id, &path, host, sid)?;
        let pid = existing
            .as_ref()
            .map(|pw| pw.pending_id.clone())
            .unwrap_or_else(|| format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]));
        let (op, asset_rel_path, proposed_asset_base64, base_asset_sha256) = match existing.as_ref() {
            Some(prev) if prev.op == "create_board" => (
                "create_board".to_string(),
                prev.asset_rel_path.clone(),
                prev.proposed_asset_base64.clone(),
                prev.base_asset_sha256.clone(),
            ),
            _ => ("update".to_string(), None, None, None),
        };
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
            op,
            rel_path: path.clone(),
            proposed_raw: Some(proposed),
            base_etag: Some(base_etag),
            asset_rel_path,
            proposed_asset_base64,
            base_asset_sha256,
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
    if path.split('/').next().is_some_and(|s| s.eq_ignore_ascii_case(".trash")) {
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
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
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

fn insert_board_markdown(base: &str, markdown: &str, heading: Option<&str>, insert_after: Option<&str>) -> Result<String> {
    let eol = if base.contains("\r\n") { "\r\n" } else { "\n" };
    if let Some(anchor) = insert_after.map(str::trim).filter(|s| !s.is_empty()) {
        let norm_anchor = if base.contains("\r\n") && !anchor.contains("\r\n") {
            anchor.replace('\n', "\r\n")
        } else {
            anchor.to_string()
        };
        let matches = base.matches(&norm_anchor).count();
        if matches == 0 {
            anyhow::bail!("Could not find insertAfter anchor text in note.");
        }
        if matches > 1 {
            anyhow::bail!("insertAfter anchor matched {matches} times; provide more surrounding context.");
        }
        let replacement = format!("{norm_anchor}{eol}{eol}{markdown}");
        return Ok(base.replacen(&norm_anchor, &replacement, 1));
    }
    let mut next = base.to_string();
    if !next.ends_with('\n') && !next.is_empty() {
        next.push_str(eol);
    }
    if let Some(h) = heading.map(str::trim).filter(|s| !s.is_empty()) {
        next.push_str(eol);
        if !h.starts_with('#') {
            next.push_str("## ");
        }
        next.push_str(h);
        next.push_str(eol);
        next.push_str(eol);
    } else if !next.is_empty() {
        next.push_str(eol);
    }
    next.push_str(markdown);
    if !next.ends_with('\n') {
        next.push_str(eol);
    }
    Ok(next)
}

async fn handle_ai_patch_board(
    engine: &Arc<Engine>,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    board::validate_patch_board_args(&args)?;
    let rel_ref = args["relPath"]
        .as_str()
        .or_else(|| args["path"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing required 'relPath' argument."))?
        .to_string();
    if !board::is_excalidraw_path(&rel_ref) {
        return Ok(err_text(format!(
            "'{rel_ref}' is not an .excalidraw.png whiteboard."
        )));
    }
    let note_path_opt = args["notePath"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ensure_markdown_path)
        .transpose()?;

    // 1. Resolve vault, check lock & read current board (or staged proposal in confirm mode)
    let eng_prep = engine.clone();
    let vault_id_arg = args["vaultId"].as_str().map(str::to_string);
    let rel_ref_c = rel_ref.clone();
    let note_path_c = note_path_opt.clone();
    let host_c = host.to_string();
    let sid_c = sid.to_string();
    let confirm_mode = settings.write_policy == "confirm";

    let (vault, canonical_rel, source_b64, disk_sha, existing_pending_id) =
        tokio::task::spawn_blocking(move || -> Result<(VaultConfig, String, String, String, Option<String>)> {
            let vault = eng_prep.resolve_vault(vault_id_arg.as_deref())?;
            let (canonical_rel, _, disk_bytes, _) =
                resolve_existing_image_asset(&vault, note_path_c.as_deref(), &rel_ref_c)?;
            // Confirm existing file is a valid Excalidraw PNG before requesting UI render
            board::decode_excalidraw_png(&disk_bytes)?;
            if eng_prep.is_board_locked(&vault.id, &canonical_rel) {
                anyhow::bail!(
                    "Whiteboard '{canonical_rel}' is currently open in the Excalidraw editor; ask the user to close it before applying AI edits."
                );
            }
            let disk_sha = Engine::bytes_sha256_hex(&disk_bytes);
            if confirm_mode {
                if let Some(staged) = find_staged_board_patch(&eng_prep, &vault.id, &canonical_rel, &host_c, &sid_c)? {
                    if let Some(staged_b64) = staged.proposed_asset_base64 {
                        return Ok((
                            vault,
                            canonical_rel,
                            staged_b64,
                            staged.base_asset_sha256.unwrap_or(disk_sha),
                            Some(staged.pending_id),
                        ));
                    }
                }
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(&disk_bytes);
            Ok((vault, canonical_rel, b64, disk_sha, None))
        })
        .await??;

    // 2. Ask connected desktop/web UI to apply semantic patch and re-render `.excalidraw.png` offscreen
    let render_payload = json!({
        "mode": "patch",
        "vaultId": vault.id,
        "relPath": canonical_rel,
        "sourceBase64": source_b64,
        "ops": args.get("ops").cloned().unwrap_or(Value::Null),
        "replaceMermaid": args.get("replaceMermaid").cloned().unwrap_or(Value::Null),
    });
    let new_bytes = engine.request_board_render(render_payload).await?;
    let new_scene = board::decode_excalidraw_png(&new_bytes)?;
    let summary_obj = board::summarize_board_scene(&new_scene);

    let board_name = canonical_rel
        .rsplit('/')
        .next()
        .unwrap_or(&canonical_rel)
        .to_string();
    let summary_text = args["summary"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Update whiteboard '{board_name}'"));

    let display_path = note_path_opt.clone().unwrap_or_else(|| canonical_rel.clone());
    let new_b64 = base64::engine::general_purpose::STANDARD.encode(&new_bytes);

    // 3. Stage in confirm mode OR write atomically with binary Undo in direct mode
    let eng_commit = engine.clone();
    let host_owned = host.to_string();
    let sid_owned = sid.to_string();
    let actor_owned = actor.to_string();
    let vault_c = vault.clone();
    let canonical_c = canonical_rel.clone();
    let display_c = display_path.clone();
    let summary_c = summary_text.clone();
    let new_bytes_len = new_bytes.len();

    let out = tokio::task::spawn_blocking(move || -> Result<Value> {
        let note_title = note_path_opt
            .as_deref()
            .and_then(|np| eng_commit.parse_meta_for_path(&vault_c, np).map(|m| m.title))
            .unwrap_or_else(|| board_name.to_string());
        if confirm_mode {
            let pid = existing_pending_id
                .unwrap_or_else(|| format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]));
            eng_commit.queue_pending_write(PendingWrite {
                pending_id: pid.clone(),
                vault_id: vault_c.id.clone(),
                op: "patch_board".into(),
                rel_path: display_c.clone(),
                proposed_raw: None,
                base_etag: None,
                asset_rel_path: Some(canonical_c.clone()),
                proposed_asset_base64: Some(new_b64),
                base_asset_sha256: Some(disk_sha),
                summary: summary_c.clone(),
                host_id: host_owned.clone(),
                session_id: sid_owned.clone(),
                created_at: now_ms(),
            })?;
            eng_commit.emit_activity(
                &host_owned,
                &sid_owned,
                "pending_write",
                &vault_c.id,
                &display_c,
                &note_title,
                &summary_c,
                None,
                Some(&pid),
            );
            return Ok(json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "relPath": canonical_c,
                "notePath": note_path_opt,
                "bytes": new_bytes_len,
                "summary": summary_obj,
            }));
        }

        let undo_id = eng_commit.apply_board_patch_direct(
            &vault_c,
            &canonical_c,
            note_path_opt.as_deref(),
            &new_bytes,
            Some(&disk_sha),
            false,
            &actor_owned,
        )?;
        eng_commit.emit_activity(
            &host_owned,
            &sid_owned,
            "updated",
            &vault_c.id,
            &display_c,
            &note_title,
            &summary_c,
            Some(&undo_id),
            None,
        );
        Ok(json!({
            "relPath": canonical_c,
            "notePath": note_path_opt,
            "undoId": undo_id,
            "bytes": new_bytes_len,
            "summary": summary_obj,
        }))
    })
    .await??;

    Ok(ok_text(serde_json::to_string_pretty(&out)?))
}

async fn handle_ai_create_board(
    engine: &Arc<Engine>,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    board::validate_create_board_args(&args)?;
    let note_path_opt = args["notePath"]
        .as_str()
        .or_else(|| args["path"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ensure_markdown_path)
        .transpose()?;

    let eng_prep = engine.clone();
    let vault_id_arg = args["vaultId"].as_str().map(str::to_string);
    let note_path_c = note_path_opt.clone();
    let host_c = host.to_string();
    let sid_c = sid.to_string();
    let settings_c = settings.clone();
    let filename_hint = args["filename"].as_str().map(str::to_string);

    let (vault, asset_rel, base_note_opt, existing_pending_id) =
        tokio::task::spawn_blocking(
            move || -> Result<(VaultConfig, String, Option<(String, String)>, Option<String>)> {
                let vault = eng_prep.resolve_vault(vault_id_arg.as_deref())?;
                let mut existing_pid: Option<String> = None;
                let base_note = if let Some(ref np) = note_path_c {
                    if settings_c.write_policy == "confirm" {
                        if let Some(prev) = find_staged_update(&eng_prep, &vault.id, np, &host_c, &sid_c)? {
                            if prev.op == "create_board" && prev.proposed_asset_base64.is_some() {
                                anyhow::bail!(
                                    "Note '{np}' already has a pending whiteboard creation awaiting user confirmation; ask the user to accept or discard it before creating another whiteboard in the same note."
                                );
                            }
                            existing_pid = Some(prev.pending_id);
                        }
                    }
                    Some(load_base_for_ai_edit(&eng_prep, &host_c, &sid_c, &settings_c, &vault, np)?)
                } else {
                    None
                };
                let asset_rel = allocate_board_rel_path(&vault, filename_hint.as_deref());
                Ok((vault, asset_rel, base_note, existing_pid))
            },
        )
        .await??;

    // Ask connected desktop/web UI to render the new `.excalidraw.png` offscreen
    let render_payload = json!({
        "mode": "create",
        "vaultId": vault.id,
        "mermaid": args.get("mermaid").cloned().unwrap_or(Value::Null),
        "nodes": args.get("nodes").cloned().unwrap_or(Value::Null),
        "arrows": args.get("arrows").cloned().unwrap_or(Value::Null),
        "theme": args.get("theme").cloned().unwrap_or(Value::Null),
    });
    let new_bytes = engine.request_board_render(render_payload).await?;
    let new_scene = board::decode_excalidraw_png(&new_bytes)?;
    let summary_obj = board::summarize_board_scene(&new_scene);

    let alt = args["alt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Whiteboard")
        .replace(['[', ']', '\r', '\n'], "");
    let markdown = format!("![{alt}]({asset_rel})");

    let (proposed_note_raw, base_note_etag) = if let Some((base_raw, etag)) = base_note_opt {
        let updated = insert_board_markdown(
            &base_raw,
            &markdown,
            args["heading"].as_str(),
            args["insertAfter"].as_str(),
        )?;
        (Some(updated), Some(etag))
    } else {
        (None, None)
    };

    let confirm_mode = settings.write_policy == "confirm";
    let display_path = note_path_opt.clone().unwrap_or_else(|| asset_rel.clone());
    let summary_text = args["summary"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Create whiteboard '{alt}'"));
    let new_b64 = base64::engine::general_purpose::STANDARD.encode(&new_bytes);
    let new_bytes_len = new_bytes.len();

    let eng_commit = engine.clone();
    let host_owned = host.to_string();
    let sid_owned = sid.to_string();
    let actor_owned = actor.to_string();
    let vault_c = vault.clone();
    let asset_rel_c = asset_rel.clone();
    let display_c = display_path.clone();
    let markdown_c = markdown.clone();
    let summary_c = summary_text.clone();

    let out = tokio::task::spawn_blocking(move || -> Result<Value> {
        let note_title = note_path_opt
            .as_deref()
            .and_then(|np| eng_commit.parse_meta_for_path(&vault_c, np).map(|m| m.title))
            .unwrap_or_else(|| alt.clone());
        if confirm_mode {
            let pid = existing_pending_id
                .unwrap_or_else(|| format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]));
            eng_commit.queue_pending_write(PendingWrite {
                pending_id: pid.clone(),
                vault_id: vault_c.id.clone(),
                op: "create_board".into(),
                rel_path: display_c.clone(),
                proposed_raw: proposed_note_raw,
                base_etag: base_note_etag,
                asset_rel_path: Some(asset_rel_c.clone()),
                proposed_asset_base64: Some(new_b64),
                base_asset_sha256: None,
                summary: summary_c.clone(),
                host_id: host_owned.clone(),
                session_id: sid_owned.clone(),
                created_at: now_ms(),
            })?;
            eng_commit.emit_activity(
                &host_owned,
                &sid_owned,
                "pending_write",
                &vault_c.id,
                &display_c,
                &note_title,
                &summary_c,
                None,
                Some(&pid),
            );
            return Ok(json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "relPath": asset_rel_c,
                "markdown": markdown_c,
                "notePath": note_path_opt,
                "bytes": new_bytes_len,
                "summary": summary_obj,
            }));
        }

        let undo_id = eng_commit.apply_board_create_direct(
            &vault_c,
            &asset_rel_c,
            &new_bytes,
            note_path_opt.as_deref(),
            proposed_note_raw.as_deref(),
            base_note_etag.as_deref(),
            false,
            &actor_owned,
        )?;
        eng_commit.emit_activity(
            &host_owned,
            &sid_owned,
            "updated",
            &vault_c.id,
            &display_c,
            &note_title,
            &summary_c,
            Some(&undo_id),
            None,
        );
        Ok(json!({
            "relPath": asset_rel_c,
            "markdown": markdown_c,
            "notePath": note_path_opt,
            "undoId": undo_id,
            "bytes": new_bytes_len,
            "summary": summary_obj,
        }))
    })
    .await??;

    Ok(ok_text(serde_json::to_string_pretty(&out)?))
}
