//! `yi_notes` Client MCP server: 2-tool progressive disclosure (`notes_guide` + `notes_call`)
//! allowing AI tools on any connected host (local, SSH, relay) to read and update the desktop's
//! unified Markdown and Jupyter Notebook vault, including platform-native AI Artifacts.

use crate::board;
use crate::canvas;
use crate::engine::{Engine, SessionModeState};
use crate::html;
use crate::markdown::{
    apply_properties, detect_secret, parse_doc, parse_image_refs, prop_string, split_frontmatter,
    toggle_check_at_line, toggle_check_by_text, validate_property_keys,
};
use crate::notebook;
use crate::store::now_ms;
use crate::types::{NotesSettings, PendingWrite, VaultConfig};
use crate::vault::{
    allocate_board_rel_path, ensure_markdown_path, ensure_note_path, ensure_text_note_path,
    nfc_lower, normalize_folder, read_image_asset, resolve_existing_image_asset, resolve_in_vault,
    sanitize_filename, strip_note_ext, MAX_NOTE_BYTES,
};
use anyhow::Result;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use yi_proto::ClientMcp;

pub const NOTES_SERVER: &str = "yi_notes";
/// Safety cap for images returned via MCP content blocks (6 MiB raw -> ~8 MiB base64).
const MAX_MCP_ASSET_BYTES: usize = 6 * 1024 * 1024;

/// Effective 3-tier write permission for an AI session interacting with `yi_notes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteAccess {
    Full,
    ArtifactsOnly,
    ReadOnly,
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Build the canonical host-agnostic `yi-note://` URL for a note or notebook inside a vault.
pub fn build_note_url(vault_id: &str, rel_path: &str) -> String {
    let enc_vault = percent_encode_segment(vault_id.trim());
    let clean = rel_path.trim().replace('\\', "/");
    let enc_path = clean
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("yi-note://{enc_vault}/{enc_path}")
}

/// Build a clickable Markdown link `[escaped_title](yi-note://...)` for in-chat citations.
pub fn build_markdown_link(title: &str, vault_id: &str, rel_path: &str) -> String {
    let url = build_note_url(vault_id, rel_path);
    let raw_title = title.trim();
    let label = if raw_title.is_empty() {
        strip_note_ext(rel_path.rsplit('/').next().unwrap_or(rel_path))
    } else {
        raw_title
    };
    let escaped = label
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('\r', " ")
        .replace('\n', " ");
    format!("[{escaped}]({url})")
}

fn build_artifact_header(
    vault_id: &str,
    rel_path: &str,
    title: &str,
    doc_kind: &str,
    artifact_type: Option<&str>,
) -> Value {
    let note_url = build_note_url(vault_id, rel_path);
    let markdown_link = build_markdown_link(title, vault_id, rel_path);
    let mut obj = Map::new();
    obj.insert("vaultId".into(), json!(vault_id));
    obj.insert("path".into(), json!(rel_path));
    obj.insert("title".into(), json!(title));
    obj.insert("docKind".into(), json!(doc_kind));
    if let Some(at) = artifact_type.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("artifactType".into(), json!(at));
    }
    obj.insert("noteUrl".into(), json!(note_url));
    obj.insert("markdownLink".into(), json!(markdown_link));
    Value::Object(obj)
}

/// Serialize a JSON response object with `"artifact"` guaranteed as the FIRST key (compact `<300B` header),
/// followed by pretty-printed remaining fields.
fn format_json_with_artifact_first(artifact: Value, mut payload: Map<String, Value>) -> Result<String> {
    payload.remove("artifact");
    let art_json = serde_json::to_string(&artifact)?;
    if payload.is_empty() {
        return Ok(format!("{{\n  \"artifact\": {art_json}\n}}"));
    }
    let rest_pretty = serde_json::to_string_pretty(&Value::Object(payload))?;
    if let Some(inner) = rest_pretty.strip_prefix("{\n") {
        Ok(format!("{{\n  \"artifact\": {art_json},\n{inner}"))
    } else {
        let mut full = Map::new();
        full.insert("artifact".into(), artifact);
        Ok(serde_json::to_string_pretty(&Value::Object(full))?)
    }
}

fn ok_json_with_artifact(artifact: Value, payload: Value) -> Result<Value> {
    let map = match payload {
        Value::Object(m) => m,
        other => {
            let mut m = Map::new();
            m.insert("result".into(), other);
            m
        }
    };
    Ok(ok_text(format_json_with_artifact_first(artifact, map)?))
}

fn build_artifact_instructions(settings: &NotesSettings) -> Option<String> {
    if !settings.mcp_enabled || !settings.artifact_enabled || settings.write_policy == "readonly" {
        return None;
    }
    let plan_clause = if settings.allow_artifacts_in_plan {
        "In plan mode, you may still save and update your readable plan or design artifact in yi_notes while preserving any native plan-exit or confirmation protocol interactions required by your runtime."
    } else {
        "In plan mode, artifact writes are currently disabled; present your plan inline and preserve any native plan-exit protocol interactions."
    };
    Some(format!(
        "Platform Notes & Artifacts (yi_notes):\n\
         - When producing user-facing deliverables, save them via yi_notes instead of private local directories:\n\
           * Long-form documents (research summaries, reports, implementation plans, architecture designs, walkthroughs, tutorials): `notes_call` with `create_artifact` (Markdown `.md`).\n\
           * Interactive visual artifacts (dashboards, interactive charts, UI prototypes, standalone HTML/CSS/JS/SVG apps, rich visual reports): `notes_call` with `create_html` (or `create_artifact` with `format: \"html\"`) to save a sandbox-rendered `.html` artifact.\n\
           * Computational / data analysis notebooks: `notes_call` with `create_notebook` (`artifact: true`, `.ipynb`).\n\
         - To revise an artifact you already created in this session, iterate in place with `patch_text`, `update`, or `update_notebook` rather than creating duplicates.\n\
         - After creating or updating an artifact, cite the exact returned `artifact.markdownLink` (a clickable `yi-note://` link) together with a concise summary in chat instead of pasting the entire long document or HTML verbatim.\n\
         - Keep repository source code, tests, and repository-committed documentation edits inside the project repository.\n\
         - {plan_clause}\n\
         - If desktop yi_notes is offline or unavailable, fall back cleanly to normal inline Markdown in chat."
    ))
}

/// Build the `ClientMcp` registration spec passed in `session.create` / `session.setClientMcp`.
pub fn client_mcp_spec(client_id: &str, settings: &NotesSettings) -> ClientMcp {
    let readonly = settings.write_policy == "readonly";
    let tools = vec![
        json!({
            "name": "notes_guide",
            "description": "Discover available yi_notes actions and schemas for reading/writing the user's unified local Markdown, HTML Artifact, JSON Canvas (.canvas), and Jupyter Notebook vault (Obsidian-compatible).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "description": "Optional action name (e.g. 'list', 'get', 'get_asset', 'get_board', 'get_canvas', 'get_cell_image', 'search', 'create_artifact', 'create_html', 'create_canvas', 'patch_canvas', 'create_notebook', 'update_notebook', 'create', 'patch_text', 'patch_board', 'create_board', 'update', 'append', 'toggle_check', 'daily', 'link_session') for detailed arguments."
                    }
                }
            }
        }),
        json!({
            "name": "notes_call",
            "description": if readonly {
                "Execute a read-only yi_notes action (vaults, list, get, get_asset, get_board, get_canvas, get_cell_image, search, daily). Call notes_guide first if unsure of parameters."
            } else {
                "Execute a yi_notes action (read: vaults/list/get/get_asset/get_board/get_canvas/get_cell_image/search/daily; write: create_artifact/create_html/create_canvas/patch_canvas/create_notebook/update_notebook/create/patch_text/patch_board/create_board/update/append/toggle_check/link_session/delete/undo). Prefer create_artifact (Markdown, format='html', or format='canvas'), create_html (.html), create_canvas (.canvas), and create_notebook (.ipynb) for user deliverables, patch_text/update for .md/.html edits, patch_canvas for .canvas boards, update_notebook for .ipynb, and patch_board for whiteboards."
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "Action name, e.g. 'create_artifact', 'create_html', 'create_canvas', 'patch_canvas', 'get_canvas', 'create_notebook', 'update_notebook', 'get', 'get_cell_image', 'patch_text', 'search'." },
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
        instructions: build_artifact_instructions(settings),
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

fn artifact_root_folder(settings: &NotesSettings) -> String {
    let norm = normalize_folder(&settings.artifact_folder).unwrap_or_default();
    if norm.is_empty() || norm.split('/').any(|s| s.starts_with('.')) {
        "AI Artifacts".to_string()
    } else {
        norm
    }
}

fn is_folder_inside_root(folder: &str, root_folder: &str) -> bool {
    let f_low = nfc_lower(folder.trim_matches('/'));
    let r_low = nfc_lower(root_folder.trim_matches('/'));
    !r_low.is_empty() && (f_low == r_low || f_low.starts_with(&format!("{r_low}/")))
}

fn is_path_inside_root(rel_path: &str, root_folder: &str) -> bool {
    let p_low = nfc_lower(rel_path.trim_matches('/'));
    let r_low = nfc_lower(root_folder.trim_matches('/'));
    !r_low.is_empty() && p_low.starts_with(&format!("{r_low}/"))
}

fn resolve_artifact_vault(engine: &Engine, settings: &NotesSettings) -> Result<VaultConfig> {
    if let Some(ref vid) = settings.artifact_vault_id {
        if !vid.trim().is_empty() {
            if let Ok(v) = engine.resolve_vault(Some(vid)) {
                return Ok(v);
            }
        }
    }
    engine.resolve_vault(None)
}

fn effective_confirm(settings: &NotesSettings, is_artifact_write: bool) -> bool {
    if is_artifact_write {
        settings.artifact_write_mode == "followPolicy" && settings.write_policy == "confirm"
    } else {
        settings.write_policy == "confirm"
    }
}

fn is_session_owned_artifact(
    engine: &Engine,
    settings: &NotesSettings,
    vault_id: &str,
    rel_path: &str,
    host: &str,
    sid: &str,
) -> Result<bool> {
    if sid.is_empty() {
        return Ok(false);
    }
    let artifact_vault = resolve_artifact_vault(engine, settings)?;
    if vault_id != artifact_vault.id {
        return Ok(false);
    }
    let root_folder = artifact_root_folder(settings);
    if !is_path_inside_root(rel_path, &root_folder) {
        return Ok(false);
    }
    let links = engine.store.links_for_note(vault_id, rel_path)?;
    if links
        .iter()
        .any(|l| l.host_id == host && l.session_id == sid && l.role == "artifact")
    {
        return Ok(true);
    }
    let pending = engine.store.list_pending()?;
    if pending.iter().any(|pw| {
        pw.vault_id == vault_id
            && pw.rel_path == rel_path
            && pw.op == "create"
            && pw.host_id == host
            && pw.session_id == sid
            && pw.link_role.as_deref() == Some("artifact")
    }) {
        return Ok(true);
    }
    Ok(false)
}

fn guide_text(action: Option<&str>, access: WriteAccess, settings: &NotesSettings) -> String {
    let can_write_all = access == WriteAccess::Full;
    let can_write_artifacts = matches!(access, WriteAccess::Full | WriteAccess::ArtifactsOnly);
    let art_folder = artifact_root_folder(settings);

    if let Some(a) = action.map(str::trim).filter(|s| !s.is_empty()) {
        return match a {
            "vaults" => "notes_call({ action: \"vaults\" }) -> Lists registered vaults (id, name, rootPath, isObsidian).".into(),
            "list" => "notes_call({ action: \"list\", args: { vaultId?, folder?, status?, tag?, project?, todosOnly? } }) -> Lists note & notebook metadata, folders, tags, and task counts.".into(),
            "get" => "notes_call({ action: \"get\", args: { vaultId?, path, includeBacklinks?: true, followLinksDepth?: 0|1, expandEmbeds?: false } }) -> Reads a Markdown note (full text, YAML properties, outline, wikilinks, backlinks, attachments; optionally expands ![[...]] transclusions up to depth 2 when expandEmbeds=true) or a slimmed .ipynb notebook cell summary, with a top-level `artifact` link header.".into(),
            "get_asset" => "notes_call({ action: \"get_asset\", args: { vaultId?, notePath?, relPath } }) -> Reads an embedded local image or whiteboard attachment (.png/.jpg/.jpeg/.gif/.webp, <= 6 MiB) inside the vault and returns an MCP image block for visual inspection.".into(),
            "get_board" => "notes_call({ action: \"get_board\", args: { vaultId?, notePath?, relPath } }) -> Decodes an embedded .excalidraw.png whiteboard and returns its compact editable topology (nodes with id/type/label/x/y/w/h, bound arrows with id/from/to/label, standalone texts, bounds, theme) for inspection or patch_board.".into(),
            "get_cell_image" => "notes_call({ action: \"get_cell_image\", args: { vaultId?, path, cellIndex, outputIndex?: 0, mime? } }) -> Extracts an embedded raster image output (PNG/JPEG/GIF/WebP, <= 6 MiB) from a Jupyter notebook (.ipynb) cell and returns an MCP image block.".into(),
            "search" => "notes_call({ action: \"search\", args: { vaultId?, query, caseSensitive?: false, regex?: false, limit?: 30 } }) -> Full-text FTS5 + structural Obsidian search supporting boolean (A OR B) -C, \"phrase\", /regex/i, match-case:, ignore-case:, tag:#sub, path:, file:, content:, [prop:val], line:(), block:(), section:(), task:, task-todo:, task-done:, returning grouped line-level matches.".into(),
            "daily" => if !can_write_all {
                "notes_call({ action: \"daily\", args: { vaultId?, date?: \"YYYY-MM-DD\" } }) -> Opens an existing daily note (creating new daily notes is disabled in read-only or plan/ArtifactsOnly mode).".into()
            } else {
                "notes_call({ action: \"daily\", args: { vaultId?, date?: \"YYYY-MM-DD\" } }) -> Opens an existing daily note or creates it if missing (queues for confirmation when writePolicy is confirm).".into()
            },
            "create_artifact" if can_write_artifacts => format!(
                "notes_call({{ action: \"create_artifact\", args: {{ title, body?, html?, format?: \"markdown\"|\"html\", artifactType?: \"report\"|\"plan\"|\"design\"|\"research\"|\"walkthrough\"|\"tutorial\"|\"html\"|\"dashboard\"|\"prototype\", project?, folder?, tags?, properties?, vaultId? }} }}) -> Creates a Markdown (.md) or interactive HTML (.html, when format='html') AI artifact under '{art_folder}/' (grouped by {group}), links the current session with role 'artifact', and returns a top-level `artifact` header with `noteUrl` and `markdownLink`.",
                group = settings.artifact_group_by
            ),
            "create_html" if can_write_artifacts => format!(
                "notes_call({{ action: \"create_html\", args: {{ title, html, artifact?: true|false, artifactType?: \"html\"|\"dashboard\"|\"prototype\"|\"visualization\"|\"report\", project?, folder?, vaultId? }} }}) -> Creates a standalone interactive HTML (.html, <= 2 MiB) artifact rendered in Yi Console's sandboxed preview pane. When `artifact: true` (default) or in plan/ArtifactsOnly mode, routes into '{art_folder}/' and links role 'artifact'; returns top-level `artifact` header with `markdownLink`."
            ),
            "create_notebook" if can_write_artifacts => format!(
                "notes_call({{ action: \"create_notebook\", args: {{ title, cells: [{{ cellType: \"markdown\"|\"code\"|\"raw\", source, outputs? }}], kernelLang?: \"python\", artifact?: true|false, artifactType?, project?, folder?, properties?, vaultId? }} }}) -> Creates a valid nbformat 4.5 .ipynb notebook. When `artifact: true` (or in plan/ArtifactsOnly mode), routes into '{art_folder}/' and links role 'artifact'; returns top-level `artifact` header with `markdownLink`."
            ),
            "get_canvas" => "notes_call({ action: \"get_canvas\", args: { vaultId?, path } }) -> Reads a JSON Canvas 1.0 (.canvas) board (nodes, edges, metadata) and returns top-level `artifact` link header.".into(),
            "create_canvas" if can_write_artifacts => format!(
                "notes_call({{ action: \"create_canvas\", args: {{ title, nodes?: [...], edges?: [...], raw?, artifact?: true|false, project?, folder?, vaultId? }} }}) -> Creates a JSON Canvas 1.0 (.canvas, <= 5 MiB) infinite board with text/file/link/group cards and edges. When `artifact: true` or in plan/ArtifactsOnly mode, routes into '{art_folder}/' and links role 'artifact'; returns top-level `artifact` header with `markdownLink`."
            ),
            "patch_canvas" if can_write_artifacts => "notes_call({ action: \"patch_canvas\", args: { vaultId?, path, addNodes?: [...], updateNodes?: [{ id, ... }], removeNodes?: [\"id\"], addEdges?: [...], updateEdges?: [{ id, ... }], removeEdges?: [\"id\"], summary? } }) -> Losslessly patches an existing JSON Canvas 1.0 (.canvas) board while preserving untouched nodes/edges/unknown fields, rejecting .canvas nesting cycles, and recording an undo snapshot.".into(),
            "update_notebook" if can_write_artifacts => "notes_call({ action: \"update_notebook\", args: { vaultId?, path, op?: \"replace_cells\"|\"update_cell\"|\"insert_cell\"|\"delete_cell\"|\"clear_outputs\", ops?: [...], cellIndex?, cellId?, cellType?, source?, cell?, cells?, properties?, summary? } }) -> Applies lossless cell-level operations on a .ipynb notebook and returns top-level `artifact` link header.".into(),
            "patch_board" if can_write_artifacts => "notes_call({ action: \"patch_board\", args: { vaultId?, notePath?, relPath, ops?: [{ op: \"update_label\", id, text } | { op: \"add_node\", id?, type?: \"rectangle\"|\"diamond\"|\"ellipse\", label, near?: { id, side: \"right\"|\"left\"|\"bottom\"|\"top\", gap? }, x?, y?, w?, h?, strokeColor?, backgroundColor? } | { op: \"add_arrow\", from, to, label?, dashed? } | { op: \"update_style\", id, strokeColor?, backgroundColor?, strokeStyle?, strokeWidth? } | { op: \"move\", id, dx?, dy?, x?, y? } | { op: \"delete\", id }], replaceMermaid?: \"...\", summary? } }) -> Surgically edits an existing .excalidraw.png whiteboard while preserving all untouched manual layout, re-rendering its PNG preview and recording a binary undo snapshot.".into(),
            "create_board" if can_write_artifacts => "notes_call({ action: \"create_board\", args: { vaultId?, notePath?, mermaid?: \"...\", nodes?: [{ id, type?, label, x?, y?, w?, h? }], arrows?: [{ from, to, label?, dashed? }], filename?, alt?, heading?, insertAfter?, theme?: \"light\"|\"dark\", summary? } }) -> Creates a new draggable .excalidraw.png whiteboard from Mermaid or structured nodes/arrows, optionally inserting it into notePath.".into(),
            "create" if can_write_all => "notes_call({ action: \"create\", args: { vaultId?, folder?, title, body?, properties?: { status?, priority?, project?, tags? }, linkCurrentSession?: true } }) -> Creates a Markdown note and returns its path, undoId, and top-level `artifact` link header.".into(),
            "patch_text" if can_write_artifacts => "notes_call({ action: \"patch_text\", args: { vaultId?, path, edits?: [{ oldText, newText }], oldText?, newText?, startLine?, endLine?, replacement?, summary? } }) -> Applies surgical edits on a .md note or .html artifact using ONE of three modes: (1) line range `startLine`+`endLine`+`replacement`, (2) batch `edits: [{ oldText, newText }]`, or (3) single `oldText`+`newText` (`oldText` must match uniquely).".into(),
            "update" if can_write_artifacts => "notes_call({ action: \"update\", args: { vaultId?, path, raw?, html?, body?, properties?, replaceProperties?: false } }) -> Updates a .md note (body and/or YAML frontmatter) or .html artifact (pass `html` or `raw`). `raw`/`html` replaces the entire file.".into(),
            "append" if can_write_artifacts => "notes_call({ action: \"append\", args: { vaultId?, path, text, heading? } }) -> Appends Markdown text to the end of a note (or under an optional heading).".into(),
            "toggle_check" if can_write_artifacts => "notes_call({ action: \"toggle_check\", args: { vaultId?, path, line?: 12, matchText?: \"substring\", checked: true } }) -> Checks or unchecks a Markdown task item by 1-based line number or matching text.".into(),
            "link_session" if can_write_all => "notes_call({ action: \"link_session\", args: { vaultId?, path, role? } }) -> Links the current AI session to a note or notebook in sidecar metadata (never pollutes files).".into(),
            "delete" if can_write_all => "notes_call({ action: \"delete\", args: { vaultId?, path } }) -> Soft-deletes a note or notebook into .trash/ with undo support.".into(),
            "undo" if can_write_artifacts => "notes_call({ action: \"undo\", args: { undoId } }) -> Reverts a previous note write if unmodified since.".into(),
            _ => format!("Unknown or disabled action: {a}"),
        };
    }

    let mut s = String::from(
        "yi_notes gives access to the user's unified local Markdown/Obsidian, HTML Artifact (.html), and Jupyter Notebook (.ipynb) vault.\n\
         Read actions:\n\
         - vaults: list registered vaults\n\
         - list: list notes, HTML artifacts & notebooks by folder/status/tag/project/todosOnly\n\
         - get: read a note, HTML artifact, or slimmed .ipynb notebook summary (includes top-level `artifact` link header)\n\
         - get_asset: visually read an embedded local image or whiteboard attachment (.png/.jpg/.jpeg/.gif/.webp, <= 6 MiB)\n\
         - get_board: inspect editable nodes/arrows/texts topology inside an .excalidraw.png whiteboard\n\
         - get_canvas: read nodes and edges inside a JSON Canvas 1.0 (.canvas) board\n\
         - get_cell_image: visually read a raster image output from a .ipynb cell (<= 6 MiB)\n\
         - search: full-text CJK/ASCII search across notes, HTML artifacts, and notebooks\n\
         - daily: open today's (or date's) daily note\n",
    );
    match access {
        WriteAccess::ReadOnly => {
            s.push_str(
                "\nWrite actions are currently disabled (Notes writePolicy is readonly, or this session is in read-only review/plan mode).\n",
            );
        }
        WriteAccess::ArtifactsOnly => {
            s.push_str(&format!(
                "\nPlan-mode ArtifactsOnly write actions (scoped strictly to this session's artifacts inside '{art_folder}/'; secrets are blocked):\n\
                 - create_artifact: create a Markdown (or format='html') deliverable under '{art_folder}/' and return a clickable `yi-note://` markdownLink\n\
                 - create_html: create an interactive standalone HTML (.html) artifact under '{art_folder}/' rendered live in the sandbox preview\n\
                 - create_notebook: create a nbformat 4.5 .ipynb artifact under '{art_folder}/'\n\
                 - create_canvas / patch_canvas: create or losslessly patch a JSON Canvas 1.0 (.canvas) board under '{art_folder}/'\n\
                 - patch_text / update / append / toggle_check: iterate in place on Markdown or HTML artifacts created by this session\n\
                 - update_notebook: apply cell operations on .ipynb artifacts created by this session\n\
                 - create_board / patch_board: create or edit whiteboards embedded in this session's artifacts\n\
                 - undo: revert this session's artifact writes by undoId\n"
            ));
        }
        WriteAccess::Full => {
            s.push_str(&format!(
                "\nWrite actions (secrets are blocked; writes record undo snapshots or queue for confirmation):\n\
                 - create_artifact: create a Markdown (or format='html') AI artifact under '{art_folder}/' with session link and `yi-note://` markdownLink\n\
                 - create_html: create a standalone interactive HTML (.html) artifact under '{art_folder}/' rendered live in Yi Console's sandbox\n\
                 - create_notebook: create a valid nbformat 4.5 .ipynb notebook (set `artifact: true` to store under '{art_folder}/')\n\
                 - update_notebook: apply cell operations (replace_cells, update_cell, insert_cell, delete_cell, clear_outputs) on a .ipynb\n\
                 - create_canvas / patch_canvas: create or losslessly patch a JSON Canvas 1.0 (.canvas) board\n\
                 - create: create a new Markdown note (human-readable .md filename)\n\
                 - patch_text: surgical exact-text or line-range edits on .md notes or .html artifacts\n\
                 - patch_board: surgically edit an existing .excalidraw.png whiteboard while keeping manual layout\n\
                 - create_board: render Mermaid or structured nodes/arrows into a new draggable .excalidraw.png whiteboard\n\
                 - update: update .md body/frontmatter or replace .html artifact source\n\
                 - append: append a Markdown section/paragraph\n\
                 - toggle_check: toggle a `- [ ]` checkbox by line or matchText\n\
                 - link_session: associate the current session with a note, HTML artifact, or notebook (sidecar only)\n\
                 - delete: soft-delete to .trash/\n\
                 - undo: revert by undoId\n"
            ));
        }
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

fn resolve_access(
    engine: &Engine,
    host: &str,
    sid: &str,
    params: &Value,
) -> Result<(NotesSettings, WriteAccess)> {
    let mut settings = engine.store.get_settings()?;
    let session_policy = engine.session_write_policy(host, sid);
    let hint_perm = params["permissionMode"].as_str();
    let hint_review = params["readOnlyReview"].as_bool();
    let mode_state = engine.session_mode_state(host, sid, hint_perm, hint_review);
    if let Some(ref pol) = session_policy {
        settings.write_policy = pol.clone();
    }

    // HARD PRECEDENCE: disabled MCP, write_policy == "readonly", and readOnlyReview ALWAYS yield ReadOnly
    // and can NEVER be bypassed by artifact_write_mode == "direct" or allow_artifacts_in_plan.
    let access = if !settings.mcp_enabled
        || settings.write_policy == "readonly"
        || mode_state == SessionModeState::ReadOnlyReview
    {
        WriteAccess::ReadOnly
    } else if session_policy.is_some() {
        WriteAccess::Full
    } else {
        match mode_state {
            SessionModeState::Plan => {
                if settings.allow_artifacts_in_plan {
                    WriteAccess::ArtifactsOnly
                } else {
                    WriteAccess::ReadOnly
                }
            }
            SessionModeState::UnknownLiveHost | SessionModeState::ReadOnlyReview => {
                WriteAccess::ReadOnly
            }
            SessionModeState::Normal => WriteAccess::Full,
        }
    };
    Ok((settings, access))
}

async fn handle_async_board_write(
    engine: &Arc<Engine>,
    host: &str,
    sid: &str,
    params: &Value,
    action: &str,
    args: Value,
) -> Result<Value> {
    let (settings, access) = match resolve_access(engine, host, sid, params) {
        Ok(v) => v,
        Err(e) => return Ok(err_text(format!("{e:#}"))),
    };
    if !settings.mcp_enabled {
        return Ok(err_text("yi_notes MCP is disabled in Notes settings."));
    }
    if access == WriteAccess::ReadOnly {
        return Ok(err_text(
            "Write actions are disabled (Notes writePolicy is readonly, or this session is in read-only review/plan mode).",
        ));
    }
    let secret_text = board::collect_board_text_for_secret_check(&args);
    if let Err(e) = check_secret(&secret_text) {
        return Ok(e);
    }

    let actor = format!("ai:{host}:{sid}");
    let res = match action {
        "patch_board" => handle_ai_patch_board(engine, host, sid, &settings, access, &actor, args).await,
        "create_board" => handle_ai_create_board(engine, host, sid, &settings, access, &actor, args).await,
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
    let (settings, access) = match resolve_access(engine, host, sid, &params) {
        Ok(v) => v,
        Err(e) => return Ok(err_text(format!("{e:#}"))),
    };

    if !settings.mcp_enabled {
        return Ok(err_text("yi_notes MCP is disabled in Notes settings."));
    }

    match tool {
        "notes_guide" => {
            let act = arguments["action"].as_str();
            Ok(ok_text(guide_text(act, access, &settings)))
        }
        "notes_call" => {
            let action = arguments["action"].as_str().unwrap_or("").trim();
            let args = arguments
                .get("args")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            match dispatch_action(engine, host, sid, &params, &settings, access, action, args) {
                Ok(v) => Ok(v),
                Err(e) => Ok(err_text(format!("{e:#}"))),
            }
        }
        other => Ok(err_text(format!("Unknown yi_notes tool: {other}"))),
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_action(
    engine: &Engine,
    host: &str,
    sid: &str,
    params: &Value,
    settings: &NotesSettings,
    access: WriteAccess,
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
        "get" => handle_ai_get(engine, host, sid, args),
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
        "get_canvas" => handle_ai_get_canvas(engine, host, sid, args),
        "get_cell_image" => handle_ai_get_cell_image(engine, host, sid, args),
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
            } else if access != WriteAccess::Full {
                Ok(err_text(format!(
                    "Daily note '{rel}' does not exist yet (creating notes outside the artifact folder is disabled in read-only or plan mode)."
                )))
            } else if effective_confirm(settings, false) {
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
                    link_role: None,
                    doc_kind: Some("markdown".into()),
                    created_at: now_ms(),
                })?;
                engine.emit_activity(
                    host,
                    sid,
                    "pending_write",
                    &vault.id,
                    &rel,
                    &stem,
                    &summary,
                    None,
                    Some(&pid),
                );
                Ok(ok_text(
                    json!({ "pendingId": pid, "status": "pending_confirmation", "path": rel })
                        .to_string(),
                ))
            } else {
                match engine.cmd_daily(&args) {
                    Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
                    Err(e) => Ok(err_text(format!("{e:#}"))),
                }
            }
        }

        // ---- Mutating actions ----
        "create_artifact"
        | "create_html"
        | "create_notebook"
        | "update_notebook"
        | "create_canvas"
        | "patch_canvas"
        | "create"
        | "patch_text"
        | "update"
        | "append"
        | "toggle_check"
        | "link_session"
        | "delete"
        | "undo" => {
            if access == WriteAccess::ReadOnly {
                return Ok(err_text(
                    "Write actions are disabled (Notes writePolicy is readonly, or this session is in read-only review/plan mode).",
                ));
            }
            let actor = format!("ai:{host}:{sid}");
            match action {
                "create_artifact" => {
                    handle_ai_create_artifact(engine, host, sid, params, settings, access, &actor, args)
                }
                "create_html" => {
                    handle_ai_create_html(engine, host, sid, params, settings, access, &actor, args)
                }
                "create_notebook" => {
                    handle_ai_create_notebook(engine, host, sid, params, settings, access, &actor, args)
                }
                "update_notebook" => {
                    handle_ai_update_notebook(engine, host, sid, settings, access, &actor, args)
                }
                "create_canvas" => {
                    handle_ai_create_canvas(engine, host, sid, params, settings, access, &actor, args, false)
                }
                "patch_canvas" => {
                    handle_ai_patch_canvas(engine, host, sid, settings, access, &actor, args)
                }
                "create" => {
                    if access == WriteAccess::ArtifactsOnly {
                        let root_folder = artifact_root_folder(settings);
                        return Ok(err_text(format!(
                            "Regular 'create' is disabled in plan mode (ArtifactsOnly); use 'create_artifact', 'create_html', or 'create_notebook' to save deliverables inside '{root_folder}/'."
                        )));
                    }
                    handle_ai_create(engine, host, sid, settings, &actor, args)
                }
                "link_session" => {
                    if access == WriteAccess::ArtifactsOnly {
                        return Ok(err_text(
                            "Action 'link_session' is disabled in plan mode (ArtifactsOnly); artifacts created by this session are linked automatically.",
                        ));
                    }
                    let mut p = args;
                    p["hostId"] = json!(host);
                    p["sessionId"] = json!(sid);
                    match engine.cmd_links_add(&p) {
                        Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
                        Err(e) => Ok(err_text(format!("{e:#}"))),
                    }
                }
                "delete" => {
                    if access == WriteAccess::ArtifactsOnly {
                        return Ok(err_text(
                            "Action 'delete' is disabled in plan mode (ArtifactsOnly).",
                        ));
                    }
                    handle_ai_delete(engine, host, sid, settings, &actor, args)
                }
                "undo" => {
                    if access == WriteAccess::ArtifactsOnly {
                        let undo_id = args["undoId"].as_str().unwrap_or("").trim();
                        let Some(entry) = engine.store.get_history(undo_id)? else {
                            return Ok(err_text("Undo record not found or already applied."));
                        };
                        let owned = entry.actor == actor
                            && is_session_owned_artifact(
                                engine,
                                settings,
                                &entry.vault_id,
                                &entry.rel_path,
                                host,
                                sid,
                            )?;
                        if !owned {
                            return Ok(err_text(
                                "In plan mode (ArtifactsOnly), undo is only permitted on artifacts created by this session.",
                            ));
                        }
                    }
                    match engine.cmd_undo(&args) {
                        Ok(v) => Ok(ok_text(serde_json::to_string_pretty(&v)?)),
                        Err(e) => Ok(err_text(format!("{e:#}"))),
                    }
                }
                "patch_text" => {
                    handle_ai_patch_text(engine, host, sid, settings, access, &actor, args)
                }
                "update" => handle_ai_update(engine, host, sid, settings, access, &actor, args),
                "append" => handle_ai_append(engine, host, sid, settings, access, &actor, args),
                "toggle_check" => {
                    handle_ai_toggle_check(engine, host, sid, settings, access, &actor, args)
                }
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
    Ok(engine.store.list_pending()?.into_iter().find(|pw| {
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
    Ok(engine.store.list_pending()?.into_iter().find(|pw| {
        pw.vault_id == vault_id
            && pw.op == "patch_board"
            && pw.asset_rel_path.as_deref() == Some(asset_rel)
            && pw.host_id == host
            && pw.session_id == sid
    }))
}

/// Allocate a conflict-free vault-relative path checking BOTH disk files AND queued `pending_writes`.
fn allocate_unique_rel_path(
    engine: &Engine,
    vault: &VaultConfig,
    folder: &str,
    stem: &str,
    ext: &str,
) -> Result<String> {
    let root = Path::new(&vault.root_path);
    let pending_paths: HashSet<String> = engine
        .store
        .list_pending()?
        .into_iter()
        .filter(|pw| pw.vault_id == vault.id)
        .map(|pw| nfc_lower(&pw.rel_path))
        .collect();

    let make_cand = |suffix: Option<usize>| -> String {
        let fname = match suffix {
            None => format!("{stem}.{ext}"),
            Some(n) => format!("{stem} {n}.{ext}"),
        };
        if folder.is_empty() {
            fname
        } else {
            format!("{folder}/{fname}")
        }
    };

    let mut suffix: Option<usize> = None;
    for _ in 0..10_000 {
        let cand = make_cand(suffix);
        let full = resolve_in_vault(root, &cand, false)?;
        let low = nfc_lower(&cand);
        if !full.exists() && !pending_paths.contains(&low) {
            return Ok(cand);
        }
        suffix = Some(suffix.map_or(2, |n| n + 1));
    }
    anyhow::bail!("Could not allocate a unique filename for '{stem}.{ext}'")
}

/// Load the base document text and optional base ETag for an AI edit.
/// Checks staged `pending_writes` (including `op == "create"`) FIRST before touching disk so
/// consecutive edits stack cleanly on not-yet-approved artifacts without returning `NOT_FOUND`.
fn load_base_for_ai_edit(
    engine: &Engine,
    host: &str,
    sid: &str,
    use_confirm: bool,
    vault: &VaultConfig,
    path: &str,
) -> Result<(String, Option<String>)> {
    if use_confirm {
        if let Some(pw) = find_staged_update(engine, &vault.id, path, host, sid)? {
            if let Some(staged) = pw.proposed_raw {
                if pw.op == "create" {
                    return Ok((staged, None));
                }
                let etag = match pw.base_etag {
                    Some(e) => Some(e),
                    None => engine
                        .get_raw_file_with_etag(vault, path)
                        .ok()
                        .map(|(_, e)| e),
                };
                return Ok((staged, etag));
            }
        }
    }
    let (disk_raw, disk_etag) = engine.get_raw_file_with_etag(vault, path)?;
    Ok((disk_raw, Some(disk_etag)))
}

fn handle_ai_get(engine: &Engine, host: &str, sid: &str, args: Value) -> Result<Value> {
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_note_path(args["path"].as_str().unwrap_or(""))?;
    let is_nb = notebook::is_notebook_path(&path);
    let has_staged_create = find_staged_update(engine, &vault.id, &path, host, sid)?
        .is_some_and(|pw| pw.op == "create");

    let mut get_args = args.clone();
    get_args["vaultId"] = json!(vault.id);
    get_args["path"] = json!(path);
    if has_staged_create {
        get_args["includePendingCreate"] = json!(true);
    }
    if is_nb {
        get_args["includeFullRaw"] = json!(true);
    }

    match engine.cmd_get(&get_args) {
        Ok(mut v) => {
            let follow = args["followLinksDepth"].as_u64().unwrap_or(0);
            let linked_notes = if follow >= 1 {
                serde_json::from_value::<Vec<crate::types::OutlinkRef>>(v["outlinks"].clone())
                    .ok()
                    .map(|outlinks| engine.read_linked_note_summaries(&vault, &outlinks))
            } else {
                None
            };
            if args["includeBacklinks"].as_bool() == Some(false) {
                v["backlinks"] = json!([]);
            }
            let title = v["meta"]["title"]
                .as_str()
                .unwrap_or_else(|| strip_note_ext(path.rsplit('/').next().unwrap_or(&path)))
                .to_string();
            let artifact_type = v["meta"]["artifactType"].as_str().map(str::to_string);

            if is_nb {
                let full_raw = v["raw"].as_str().unwrap_or("");
                let mut summary = notebook::summarize_notebook_for_mcp(full_raw)?;
                let mut out = Map::new();
                out.insert("meta".into(), v["meta"].clone());
                out.insert("properties".into(), v["properties"].clone());
                out.insert("outline".into(), v["outline"].clone());
                out.insert("outlinks".into(), v["outlinks"].clone());
                out.insert("backlinks".into(), v["backlinks"].clone());
                if let Some(ln) = linked_notes {
                    out.insert("linkedNotes".into(), Value::Array(ln));
                }
                if let Some(pc) = v.get("pendingCreate").cloned() {
                    out.insert("pendingCreate".into(), pc);
                }
                if let Some(sum_obj) = summary.as_object_mut() {
                    for k in ["nbformat", "kernelLang", "cellCount", "cells", "imageOutputs"] {
                        if let Some(val) = sum_obj.remove(k) {
                            out.insert(k.into(), val);
                        }
                    }
                }
                let img_count = out
                    .get("imageOutputs")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if img_count > 0 {
                    out.insert(
                        "imageOutputsHint".into(),
                        json!(format!(
                            "This notebook has {img_count} embedded image output(s). Base64 payloads are omitted; call notes_call({{ action: \"get_cell_image\", args: {{ vaultId: {:?}, path: {:?}, cellIndex: <idx>, outputIndex: <idx> }} }}) to inspect visually.",
                            vault.id, path
                        )),
                    );
                }
                let artifact = build_artifact_header(
                    &vault.id,
                    &path,
                    &title,
                    "notebook",
                    artifact_type.as_deref(),
                );
                return ok_json_with_artifact(artifact, Value::Object(out));
            }

            if let Some(ln) = linked_notes {
                v["linkedNotes"] = Value::Array(ln);
            }
            if args["expandEmbeds"].as_bool() == Some(true)
                && !html::is_html_path(&path)
                && !canvas::is_canvas_path(&path)
            {
                if let Some(body_str) = v["body"].as_str().map(str::to_string) {
                    let g = engine.indexes.read().unwrap();
                    let empty = crate::vault::VaultIndex::default();
                    let idx = g.get(&vault.id).map(|arc| arc.as_ref()).unwrap_or(&empty);
                    let expanded = crate::embed::expand_embeds_in_markdown(&vault, idx, &path, &body_str, 2);
                    v["expandedBody"] = json!(expanded);
                }
            }
            if let Some(body_str) = v["body"].as_str() {
                let attachments = parse_image_refs(body_str);
                if !attachments.is_empty() {
                    let note_path = v["meta"]["path"].as_str().unwrap_or(&path);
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
            let doc_kind = if html::is_html_path(&path) {
                "html"
            } else if canvas::is_canvas_path(&path) {
                "canvas"
            } else {
                "markdown"
            };
            let artifact = build_artifact_header(
                &vault.id,
                &path,
                &title,
                doc_kind,
                artifact_type.as_deref(),
            );
            ok_json_with_artifact(artifact, v)
        }
        Err(e) => Ok(err_text(format!("{e:#}"))),
    }
}

fn handle_ai_get_cell_image(engine: &Engine, host: &str, sid: &str, args: Value) -> Result<Value> {
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_note_path(args["path"].as_str().unwrap_or(""))?;
    if !notebook::is_notebook_path(&path) {
        return Ok(err_text(format!(
            "'{path}' is not a .ipynb notebook. Use get_asset for Markdown attachments."
        )));
    }
    let Some(cell_index) = args["cellIndex"].as_u64() else {
        return Ok(err_text("Missing required 'cellIndex' integer argument."));
    };
    let output_index = args["outputIndex"].as_u64().unwrap_or(0);
    let mime_hint = args["mime"].as_str();

    let raw = match engine.get_raw_file_with_etag(&vault, &path) {
        Ok((disk_raw, _)) => disk_raw,
        Err(disk_err) => {
            if let Some(pw) = find_staged_update(engine, &vault.id, &path, host, sid)? {
                if let Some(staged) = pw.proposed_raw {
                    staged
                } else {
                    return Ok(err_text(format!("{disk_err:#}")));
                }
            } else {
                return Ok(err_text(format!("{disk_err:#}")));
            }
        }
    };

    match notebook::extract_cell_image(&raw, cell_index as usize, output_index as usize, mime_hint) {
        Ok((bytes, mime)) => {
            if bytes.len() > MAX_MCP_ASSET_BYTES {
                return Ok(err_text(format!(
                    "Notebook cell image is {} bytes, exceeding the {} MiB MCP transfer limit.",
                    bytes.len(),
                    MAX_MCP_ASSET_BYTES / (1024 * 1024)
                )));
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(json!({
                "content": [
                    {
                        "type": "text",
                        "text": format!("Notebook cell image: {path} cell #{cell_index} output #{output_index} ({mime}, {} bytes)", bytes.len())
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

fn resolve_artifact_destination(
    engine: &Engine,
    params: &Value,
    settings: &NotesSettings,
    access: WriteAccess,
    args: &Value,
) -> Result<(VaultConfig, String, String)> {
    let default_art_vault = resolve_artifact_vault(engine, settings)?;
    let vault = if let Some(req_vid) = args["vaultId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if access == WriteAccess::ArtifactsOnly && req_vid != default_art_vault.id {
            anyhow::bail!(
                "In plan mode (ArtifactsOnly), artifacts may only be written to the configured artifact vault '{}'.",
                default_art_vault.id
            );
        }
        engine.resolve_vault(Some(req_vid))?
    } else {
        default_art_vault
    };

    let root_folder = artifact_root_folder(settings);
    let project_raw = args["project"]
        .as_str()
        .or_else(|| params["projectName"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let project_label = project_raw.unwrap_or("General").to_string();
    let project_slug = sanitize_filename(&project_label);

    let folder = if let Some(explicit) = args["folder"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let norm = normalize_folder(explicit)?;
        if norm.split('/').any(|s| s.starts_with('.')) {
            anyhow::bail!(
                "Hidden folder segments starting with '.' are not allowed in artifact folder '{norm}'."
            );
        }
        if !is_folder_inside_root(&norm, &root_folder) {
            anyhow::bail!(
                "Artifact folder '{norm}' escapes configured artifact folder '{root_folder}'."
            );
        }
        norm
    } else {
        match settings.artifact_group_by.as_str() {
            "date" => format!("{root_folder}/{}", chrono::Local::now().format("%Y-%m-%d")),
            "flat" => root_folder,
            _ => format!("{root_folder}/{project_slug}"),
        }
    };

    Ok((vault, folder, project_label))
}

fn merge_artifact_tags(props: &mut Map<String, Value>, extra_tags: Option<&Value>, artifact_type: &str) {
    let mut tags: Vec<String> = Vec::new();
    let mut push_tag = |raw: &str| {
        let clean = raw.trim().trim_start_matches('#');
        if !clean.is_empty() && !tags.iter().any(|t| t.eq_ignore_ascii_case(clean)) {
            tags.push(clean.to_string());
        }
    };
    push_tag("ai-artifact");
    push_tag(artifact_type);

    if let Some(existing) = props.get("tags") {
        match existing {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        push_tag(s);
                    }
                }
            }
            Value::String(s) => {
                for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
                    push_tag(part);
                }
            }
            _ => {}
        }
    }
    if let Some(extra) = extra_tags {
        match extra {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        push_tag(s);
                    }
                }
            }
            Value::String(s) => {
                for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
                    push_tag(part);
                }
            }
            _ => {}
        }
    }
    props.insert(
        "tags".into(),
        Value::Array(tags.into_iter().map(Value::String).collect()),
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_ai_create_artifact(
    engine: &Engine,
    host: &str,
    sid: &str,
    params: &Value,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let (vault, folder, project_label) =
        resolve_artifact_destination(engine, params, settings, access, &args)?;
    let title = args["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Artifact");
    let fmt = args["format"]
        .as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let wants_html = fmt == "html"
        || fmt == "htm"
        || (fmt.is_empty()
            && (html::is_html_path(title)
                || (args["html"].as_str().is_some_and(|s| !s.trim().is_empty())
                    && args["body"].as_str().is_none()
                    && args["raw"].as_str().is_none())));
    if wants_html {
        return handle_ai_create_html(engine, host, sid, params, settings, access, actor, args);
    }
    let wants_canvas = fmt == "canvas"
        || (fmt.is_empty()
            && (canvas::is_canvas_path(title)
                || ((args["nodes"].is_array() || args["edges"].is_array())
                    && args["body"].as_str().is_none())));
    if wants_canvas {
        return handle_ai_create_canvas(engine, host, sid, params, settings, access, actor, args, true);
    }
    let stem = sanitize_filename(strip_note_ext(title));
    let artifact_type = args["artifactType"]
        .as_str()
        .or_else(|| args["artifact_type"].as_str())
        .or_else(|| args["type"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("report");

    let mut props = args["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    if !props.is_empty() {
        if let Err(msg) = validate_property_keys(&props) {
            return Ok(err_text(msg));
        }
    }
    props
        .entry("title".to_string())
        .or_insert_with(|| json!(title));
    props
        .entry("project".to_string())
        .or_insert_with(|| json!(project_label));
    props.insert("artifact_type".into(), json!(artifact_type));
    merge_artifact_tags(&mut props, args.get("tags"), artifact_type);

    let body = args["body"].as_str().unwrap_or("");
    let raw_base = args["raw"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| {
            if body.is_empty() {
                format!("# {title}\n\n")
            } else {
                body.to_string()
            }
        });
    let proposed = apply_properties(&raw_base, &props, false);
    if let Err(e) = check_secret(&proposed) {
        return Ok(e);
    }
    if proposed.len() > MAX_NOTE_BYTES {
        return Ok(err_text("Artifact exceeds 2 MiB size limit."));
    }

    let rel_path = allocate_unique_rel_path(engine, &vault, &folder, &stem, "md")?;
    let use_confirm = effective_confirm(settings, true);

    if use_confirm {
        let pid = format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let summary = format!("Create artifact '{title}'");
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op: "create".into(),
            rel_path: rel_path.clone(),
            proposed_raw: Some(proposed),
            base_etag: None,
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            link_role: Some("artifact".into()),
            doc_kind: Some("markdown".into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &rel_path,
            title,
            &summary,
            None,
            Some(&pid),
        );
        let artifact =
            build_artifact_header(&vault.id, &rel_path, title, "markdown", Some(artifact_type));
        return ok_json_with_artifact(
            artifact,
            json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "path": rel_path,
            }),
        );
    }

    let created = engine.create_at_exact_path(&vault, &rel_path, &proposed, actor)?;
    let final_path = created["note"]["meta"]["path"]
        .as_str()
        .unwrap_or(&rel_path)
        .to_string();
    let note_title = created["note"]["meta"]["title"]
        .as_str()
        .unwrap_or(title)
        .to_string();
    let undo_id = created["undoId"].as_str();
    if !sid.is_empty() {
        let _ = engine.link_session_internal(
            &vault.id,
            &final_path,
            host,
            sid,
            "artifact",
            params["sessionTitle"].as_str(),
            None,
        );
    }
    engine.emit_activity(
        host,
        sid,
        "created",
        &vault.id,
        &final_path,
        &note_title,
        &format!("Created artifact '{note_title}'"),
        undo_id,
        None,
    );
    let artifact = build_artifact_header(
        &vault.id,
        &final_path,
        &note_title,
        "markdown",
        Some(artifact_type),
    );
    ok_json_with_artifact(artifact, created)
}

#[allow(clippy::too_many_arguments)]
fn handle_ai_create_html(
    engine: &Engine,
    host: &str,
    sid: &str,
    params: &Value,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let is_artifact = access == WriteAccess::ArtifactsOnly
        || args["artifact"].as_bool().unwrap_or(true);
    let (vault, folder) = if is_artifact {
        let (v, f, _proj) = resolve_artifact_destination(engine, params, settings, access, &args)?;
        (v, f)
    } else {
        let v = engine.resolve_vault(args["vaultId"].as_str())?;
        let f = normalize_folder(args["folder"].as_str().unwrap_or(""))?;
        (v, f)
    };

    let title = args["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled HTML Artifact");
    let stem = sanitize_filename(strip_note_ext(title));
    let artifact_type = args["artifactType"]
        .as_str()
        .or_else(|| args["artifact_type"].as_str())
        .or_else(|| args["type"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("html");

    let raw_in = args["html"]
        .as_str()
        .or_else(|| args["raw"].as_str())
        .or_else(|| args["body"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| html::default_html_template(strip_note_ext(title)));

    let proposed = if is_artifact {
        html::inject_artifact_meta(&raw_in, strip_note_ext(title), Some(artifact_type))
    } else {
        raw_in
    };

    if let Err(e) = check_secret(&proposed) {
        return Ok(e);
    }
    if proposed.len() > html::MAX_HTML_BYTES {
        return Ok(err_text("HTML artifact exceeds 2 MiB size limit."));
    }

    let rel_path = allocate_unique_rel_path(engine, &vault, &folder, &stem, "html")?;
    let use_confirm = effective_confirm(settings, is_artifact);
    let link_role = if is_artifact { "artifact" } else { "created" };

    if use_confirm {
        let pid = format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let summary = format!("Create HTML artifact '{title}'");
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op: "create".into(),
            rel_path: rel_path.clone(),
            proposed_raw: Some(proposed),
            base_etag: None,
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            link_role: Some(link_role.into()),
            doc_kind: Some("html".into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &rel_path,
            title,
            &summary,
            None,
            Some(&pid),
        );
        let artifact = build_artifact_header(
            &vault.id,
            &rel_path,
            strip_note_ext(title),
            "html",
            Some(artifact_type),
        );
        return ok_json_with_artifact(
            artifact,
            json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "path": rel_path,
            }),
        );
    }

    let created = engine.create_at_exact_path(&vault, &rel_path, &proposed, actor)?;
    let final_path = created["note"]["meta"]["path"]
        .as_str()
        .unwrap_or(&rel_path)
        .to_string();
    let note_title = created["note"]["meta"]["title"]
        .as_str()
        .unwrap_or(strip_note_ext(title))
        .to_string();
    let undo_id = created["undoId"].as_str();
    if !sid.is_empty() {
        let _ = engine.link_session_internal(
            &vault.id,
            &final_path,
            host,
            sid,
            link_role,
            params["sessionTitle"].as_str(),
            None,
        );
    }
    engine.emit_activity(
        host,
        sid,
        "created",
        &vault.id,
        &final_path,
        &note_title,
        &format!("Created HTML artifact '{note_title}'"),
        undo_id,
        None,
    );
    let artifact = build_artifact_header(
        &vault.id,
        &final_path,
        &note_title,
        "html",
        Some(artifact_type),
    );
    ok_json_with_artifact(artifact, created)
}

#[allow(clippy::too_many_arguments)]
fn handle_ai_create_notebook(
    engine: &Engine,
    host: &str,
    sid: &str,
    params: &Value,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let explicit_artifact = args.get("artifact").and_then(Value::as_bool);
    let is_artifact = if access == WriteAccess::ArtifactsOnly {
        true
    } else if let Some(flag) = explicit_artifact {
        flag
    } else {
        let has_artifact_type = args["artifactType"]
            .as_str()
            .or_else(|| args["artifact_type"].as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if has_artifact_type {
            true
        } else if let Some(explicit_folder) = args["folder"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let norm = normalize_folder(explicit_folder)?;
            is_folder_inside_root(&norm, &artifact_root_folder(settings))
        } else {
            true
        }
    };

    let (vault, folder, project_label) = if is_artifact {
        resolve_artifact_destination(engine, params, settings, access, &args)?
    } else {
        let vault = engine.resolve_vault(args["vaultId"].as_str())?;
        let folder = normalize_folder(args["folder"].as_str().unwrap_or(""))?;
        let proj = args["project"]
            .as_str()
            .or_else(|| params["projectName"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        (vault, folder, proj)
    };

    let title = args["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Notebook");
    let stem = sanitize_filename(notebook::strip_notebook_ext(title));
    let cells = args["cells"].as_array().cloned().unwrap_or_default();
    let kernel_lang = args["kernelLang"]
        .as_str()
        .or_else(|| args["kernel_lang"].as_str())
        .or_else(|| args["language"].as_str());

    let mut yi_props = args["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    yi_props
        .entry("title".to_string())
        .or_insert_with(|| json!(title));

    let artifact_type: Option<String> = if is_artifact {
        let at = args["artifactType"]
            .as_str()
            .or_else(|| args["artifact_type"].as_str())
            .or_else(|| args["type"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("notebook")
            .to_string();
        yi_props
            .entry("project".to_string())
            .or_insert_with(|| json!(project_label));
        yi_props.insert("artifact_type".into(), json!(at));
        merge_artifact_tags(&mut yi_props, args.get("tags"), &at);
        Some(at)
    } else {
        if !project_label.is_empty() {
            yi_props
                .entry("project".to_string())
                .or_insert_with(|| json!(project_label));
        }
        prop_string(&yi_props, "artifact_type")
    };

    let nb_raw = notebook::build_notebook_json(&cells, kernel_lang, Some(&yi_props))?;
    let parsed: Value = serde_json::from_str(&nb_raw)?;
    let secret_scan = notebook::collect_text_for_secret_check(&parsed);
    if let Err(e) = check_secret(&secret_scan) {
        return Ok(e);
    }
    if nb_raw.len() > notebook::MAX_NOTEBOOK_BYTES {
        return Ok(err_text("Notebook exceeds 20 MiB size limit."));
    }

    let rel_path = allocate_unique_rel_path(engine, &vault, &folder, &stem, "ipynb")?;
    let use_confirm = effective_confirm(settings, is_artifact);
    let link_role = if is_artifact {
        Some("artifact".to_string())
    } else if args["linkCurrentSession"].as_bool().unwrap_or(true) {
        Some("created".to_string())
    } else {
        None
    };

    if use_confirm {
        let pid = format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let summary = format!("Create notebook '{title}'");
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op: "create".into(),
            rel_path: rel_path.clone(),
            proposed_raw: Some(nb_raw),
            base_etag: None,
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            link_role,
            doc_kind: Some("notebook".into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &rel_path,
            title,
            &summary,
            None,
            Some(&pid),
        );
        let artifact = build_artifact_header(
            &vault.id,
            &rel_path,
            title,
            "notebook",
            artifact_type.as_deref(),
        );
        return ok_json_with_artifact(
            artifact,
            json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "path": rel_path,
                "cellCount": cells.len(),
            }),
        );
    }

    let created = engine.create_at_exact_path(&vault, &rel_path, &nb_raw, actor)?;
    let final_path = created["note"]["meta"]["path"]
        .as_str()
        .unwrap_or(&rel_path)
        .to_string();
    let note_title = created["note"]["meta"]["title"]
        .as_str()
        .unwrap_or(title)
        .to_string();
    let undo_id = created["undoId"].as_str().map(str::to_string);
    if let Some(ref role) = link_role {
        if !sid.is_empty() {
            let _ = engine.link_session_internal(
                &vault.id,
                &final_path,
                host,
                sid,
                role,
                params["sessionTitle"].as_str(),
                None,
            );
        }
    }
    engine.emit_activity(
        host,
        sid,
        "created",
        &vault.id,
        &final_path,
        &note_title,
        &format!("Created notebook '{note_title}'"),
        undo_id.as_deref(),
        None,
    );
    let artifact = build_artifact_header(
        &vault.id,
        &final_path,
        &note_title,
        "notebook",
        artifact_type.as_deref(),
    );
    ok_json_with_artifact(
        artifact,
        json!({
            "vaultId": vault.id,
            "path": final_path,
            "created": true,
            "undoId": undo_id,
            "cellCount": cells.len(),
            "meta": created["note"]["meta"],
        }),
    )
}

fn resolve_edit_vault(
    engine: &Engine,
    settings: &NotesSettings,
    access: WriteAccess,
    vault_id: Option<&str>,
) -> Result<VaultConfig> {
    if vault_id.map_or(true, |s| s.trim().is_empty()) && access == WriteAccess::ArtifactsOnly {
        resolve_artifact_vault(engine, settings)
    } else {
        engine.resolve_vault(vault_id)
    }
}

fn handle_ai_update_notebook(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let vault = resolve_edit_vault(engine, settings, access, args["vaultId"].as_str())?;
    let path = ensure_note_path(args["path"].as_str().unwrap_or(""))?;
    if !notebook::is_notebook_path(&path) {
        return Ok(err_text(format!(
            "'{path}' is not a .ipynb notebook. Use patch_text or update for Markdown notes."
        )));
    }
    let is_session_artifact =
        is_session_owned_artifact(engine, settings, &vault.id, &path, host, sid)?;
    if access == WriteAccess::ArtifactsOnly && !is_session_artifact {
        let root_folder = artifact_root_folder(settings);
        return Ok(err_text(format!(
            "In plan mode (ArtifactsOnly), you can only update notebook artifacts created by this session inside '{root_folder}/'."
        )));
    }

    let use_confirm = effective_confirm(settings, is_session_artifact);
    let (base_raw, base_etag) =
        load_base_for_ai_edit(engine, host, sid, use_confirm, &vault, &path)?;
    let updated_raw = notebook::apply_notebook_cell_ops(&base_raw, &args)?;
    let parsed: Value = serde_json::from_str(&updated_raw)?;
    let secret_scan = notebook::collect_text_for_secret_check(&parsed);
    if let Err(e) = check_secret(&secret_scan) {
        return Ok(e);
    }
    if updated_raw.len() > notebook::MAX_NOTEBOOK_BYTES {
        return Ok(err_text("Notebook exceeds 20 MiB size limit."));
    }

    let indexed = notebook::index_notebook_from_raw_with_times(
        &vault.id,
        &path,
        &updated_raw,
        updated_raw.len() as u64,
        now_ms(),
        now_ms(),
        false,
    );
    let title = indexed.meta.title.clone();
    let artifact_type = indexed.meta.artifact_type.clone();
    let cell_count = indexed.meta.cell_count.unwrap_or(0);
    let artifact = build_artifact_header(
        &vault.id,
        &path,
        &title,
        "notebook",
        artifact_type.as_deref(),
    );

    if use_confirm {
        let existing = find_staged_update(engine, &vault.id, &path, host, sid)?;
        let pid = existing
            .as_ref()
            .map(|pw| pw.pending_id.clone())
            .unwrap_or_else(|| format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]));
        let (op, next_base_etag, link_role) = match existing.as_ref() {
            Some(prev) if prev.op == "create" => {
                ("create".to_string(), None, prev.link_role.clone())
            }
            Some(prev) => ("update".to_string(), base_etag, prev.link_role.clone()),
            None => ("update".to_string(), base_etag, None),
        };
        let (proposed_for_pending, diff_base) = if op == "update" {
            if let Ok((disk_raw, _)) = engine.get_raw_file_with_etag(&vault, &path) {
                let detached = notebook::detach_disk_matching_outputs(
                    &updated_raw,
                    &disk_raw,
                    notebook::INLINE_OUTPUT_THRESHOLD,
                )?;
                (detached, disk_raw)
            } else {
                (updated_raw, base_raw.clone())
            }
        } else {
            (updated_raw, base_raw.clone())
        };
        let diff_summary = notebook::summarize_notebook_diff(&diff_base, &proposed_for_pending);
        let summary = args["summary"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or(diff_summary);
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op,
            rel_path: path.clone(),
            proposed_raw: Some(proposed_for_pending),
            base_etag: next_base_etag,
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            link_role,
            doc_kind: Some("notebook".into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &path,
            &title,
            &summary,
            None,
            Some(&pid),
        );
        return ok_json_with_artifact(
            artifact,
            json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "path": path,
                "cellCount": cell_count,
            }),
        );
    }

    let mut save_args = json!({ "vaultId": vault.id, "path": path, "raw": updated_raw });
    if let Some(etag) = base_etag.as_deref().filter(|s| !s.is_empty()) {
        save_args["expectedEtag"] = json!(etag);
    }
    let saved = engine.cmd_save(&save_args, actor)?;
    let undo_id = saved["undoId"].as_str().map(str::to_string);
    engine.emit_activity(
        host,
        sid,
        "updated",
        &vault.id,
        &path,
        &title,
        &format!("Updated notebook '{title}'"),
        undo_id.as_deref(),
        None,
    );
    ok_json_with_artifact(
        artifact,
        json!({
            "vaultId": vault.id,
            "path": path,
            "undoId": undo_id,
            "cellCount": cell_count,
            "meta": saved["note"]["meta"],
        }),
    )
}

fn handle_ai_get_canvas(engine: &Engine, host: &str, sid: &str, args: Value) -> Result<Value> {
    let vault = engine.resolve_vault(args["vaultId"].as_str())?;
    let path = ensure_note_path(args["path"].as_str().unwrap_or(""))?;
    if !canvas::is_canvas_path(&path) {
        return Ok(err_text(format!(
            "'{path}' is not a .canvas file. Use 'get' for Markdown/HTML/Notebook files."
        )));
    }
    let (raw, etag_opt) = load_base_for_ai_edit(engine, host, sid, true, &vault, &path)?;
    let etag = etag_opt.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "nodes": [], "edges": [] }));
    let title = canvas::strip_canvas_ext(path.rsplit('/').next().unwrap_or(&path)).to_string();
    let artifact = build_artifact_header(&vault.id, &path, &title, "canvas", Some("canvas"));
    let node_count = parsed["nodes"].as_array().map(|a| a.len()).unwrap_or(0);
    let edge_count = parsed["edges"].as_array().map(|a| a.len()).unwrap_or(0);
    ok_json_with_artifact(
        artifact,
        json!({
            "vaultId": vault.id,
            "path": path,
            "etag": etag,
            "nodeCount": node_count,
            "edgeCount": edge_count,
            "canvas": parsed,
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_ai_create_canvas(
    engine: &Engine,
    host: &str,
    sid: &str,
    params: &Value,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
    force_artifact: bool,
) -> Result<Value> {
    let is_artifact = force_artifact
        || access == WriteAccess::ArtifactsOnly
        || args["artifact"].as_bool().unwrap_or(false)
        || args["artifactType"]
            .as_str()
            .or_else(|| args["artifact_type"].as_str())
            .is_some_and(|s| !s.trim().is_empty());
    let (vault, folder) = if is_artifact {
        let (v, f, _proj) = resolve_artifact_destination(engine, params, settings, access, &args)?;
        (v, f)
    } else {
        let v = engine.resolve_vault(args["vaultId"].as_str())?;
        let f = normalize_folder(args["folder"].as_str().unwrap_or(""))?;
        (v, f)
    };

    let title = args["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Canvas");
    let stem = sanitize_filename(strip_note_ext(title));

    let proposed = if let Some(raw_in) = args["raw"].as_str().filter(|s| !s.trim().is_empty()) {
        canvas::validate_and_normalize_canvas(raw_in)?
    } else if args["nodes"].is_array() || args["edges"].is_array() {
        let nodes = args["nodes"].as_array().cloned().unwrap_or_default();
        let edges = args["edges"].as_array().cloned().unwrap_or_default();
        canvas::build_canvas_json(&nodes, &edges)?
    } else {
        canvas::default_canvas_json()
    };

    if let Err(e) = check_secret(&proposed) {
        return Ok(e);
    }

    let rel_path = allocate_unique_rel_path(engine, &vault, &folder, &stem, "canvas")?;
    let cycle = {
        let g = engine.indexes.read().unwrap();
        g.get(&vault.id)
            .and_then(|idx| canvas::detect_canvas_cycle(idx, &rel_path, &proposed))
    };
    if let Some(chain) = cycle {
        return Ok(err_text(format!(
            "Canvas file card cycle detected: {}",
            chain.join(" -> ")
        )));
    }

    let use_confirm = effective_confirm(settings, is_artifact);
    let link_role = if is_artifact { "artifact" } else { "created" };

    if use_confirm {
        let pid = format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let summary = format!("Create canvas '{title}'");
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op: "create".into(),
            rel_path: rel_path.clone(),
            proposed_raw: Some(proposed),
            base_etag: None,
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            link_role: Some(link_role.into()),
            doc_kind: Some("canvas".into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &rel_path,
            title,
            &summary,
            None,
            Some(&pid),
        );
        let artifact = build_artifact_header(
            &vault.id,
            &rel_path,
            strip_note_ext(title),
            "canvas",
            Some("canvas"),
        );
        return ok_json_with_artifact(
            artifact,
            json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "path": rel_path,
            }),
        );
    }

    let created = engine.create_at_exact_path(&vault, &rel_path, &proposed, actor)?;
    let final_path = created["note"]["meta"]["path"]
        .as_str()
        .unwrap_or(&rel_path)
        .to_string();
    let note_title = created["note"]["meta"]["title"]
        .as_str()
        .unwrap_or(strip_note_ext(title))
        .to_string();
    let undo_id = created["undoId"].as_str();
    if !sid.is_empty() {
        let _ = engine.link_session_internal(
            &vault.id,
            &final_path,
            host,
            sid,
            link_role,
            params["sessionTitle"].as_str(),
            None,
        );
    }
    engine.emit_activity(
        host,
        sid,
        "created",
        &vault.id,
        &final_path,
        &note_title,
        &format!("Created canvas '{note_title}'"),
        undo_id,
        None,
    );
    let artifact = build_artifact_header(
        &vault.id,
        &final_path,
        &note_title,
        "canvas",
        Some("canvas"),
    );
    ok_json_with_artifact(artifact, created)
}

#[allow(clippy::too_many_arguments)]
fn handle_ai_patch_canvas(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let vault = resolve_edit_vault(engine, settings, access, args["vaultId"].as_str())?;
    let path = ensure_note_path(args["path"].as_str().unwrap_or(""))?;
    if !canvas::is_canvas_path(&path) {
        return Ok(err_text(format!(
            "'{path}' is not a .canvas file. Use patch_text or update_notebook for other document types."
        )));
    }
    let is_session_artifact =
        is_session_owned_artifact(engine, settings, &vault.id, &path, host, sid)?;
    if access == WriteAccess::ArtifactsOnly && !is_session_artifact {
        let root_folder = artifact_root_folder(settings);
        return Ok(err_text(format!(
            "In plan mode (ArtifactsOnly), you can only patch canvas artifacts created by this session inside '{root_folder}/'."
        )));
    }

    let use_confirm = effective_confirm(settings, is_session_artifact);
    let (base_raw, base_etag) =
        load_base_for_ai_edit(engine, host, sid, use_confirm, &vault, &path)?;
    let (updated_raw, stats) = canvas::apply_canvas_patch(&base_raw, &args)?;
    if let Err(e) = check_secret(&updated_raw) {
        return Ok(e);
    }
    let cycle = {
        let g = engine.indexes.read().unwrap();
        g.get(&vault.id)
            .and_then(|idx| canvas::detect_canvas_cycle(idx, &path, &updated_raw))
    };
    if let Some(chain) = cycle {
        return Ok(err_text(format!(
            "Canvas file card cycle detected: {}",
            chain.join(" -> ")
        )));
    }

    let title = canvas::strip_canvas_ext(path.rsplit('/').next().unwrap_or(&path)).to_string();
    let artifact = build_artifact_header(&vault.id, &path, &title, "canvas", Some("canvas"));

    if use_confirm {
        let existing = find_staged_update(engine, &vault.id, &path, host, sid)?;
        let pid = existing
            .as_ref()
            .map(|pw| pw.pending_id.clone())
            .unwrap_or_else(|| format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]));
        let (op, next_base_etag, link_role) = match existing.as_ref() {
            Some(prev) if prev.op == "create" => {
                ("create".to_string(), None, prev.link_role.clone())
            }
            Some(prev) => ("update".to_string(), base_etag, prev.link_role.clone()),
            None => ("update".to_string(), base_etag, None),
        };
        let summary = args["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!(
                    "Patch canvas '{title}' (+{} ~{} -{} nodes, +{} ~{} -{} edges)",
                    stats.added_nodes,
                    stats.updated_nodes,
                    stats.removed_nodes,
                    stats.added_edges,
                    stats.updated_edges,
                    stats.removed_edges
                )
            });
        engine.queue_pending_write(PendingWrite {
            pending_id: pid.clone(),
            vault_id: vault.id.clone(),
            op,
            rel_path: path.clone(),
            proposed_raw: Some(updated_raw),
            base_etag: next_base_etag,
            asset_rel_path: None,
            proposed_asset_base64: None,
            base_asset_sha256: None,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            link_role,
            doc_kind: Some("canvas".into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &path,
            &title,
            &summary,
            None,
            Some(&pid),
        );
        return ok_json_with_artifact(
            artifact,
            json!({
                "pendingId": pid,
                "status": "pending_confirmation",
                "path": path,
                "nodeCount": stats.total_nodes,
                "edgeCount": stats.total_edges,
            }),
        );
    }

    let mut save_args = json!({ "vaultId": vault.id, "path": path, "raw": updated_raw });
    if let Some(etag) = base_etag.as_deref().filter(|s| !s.is_empty()) {
        save_args["expectedEtag"] = json!(etag);
    }
    let saved = engine.cmd_save(&save_args, actor)?;
    let undo_id = saved["undoId"].as_str().map(str::to_string);
    engine.emit_activity(
        host,
        sid,
        "updated",
        &vault.id,
        &path,
        &title,
        &format!("Patched canvas '{title}'"),
        undo_id.as_deref(),
        None,
    );
    ok_json_with_artifact(
        artifact,
        json!({
            "vaultId": vault.id,
            "path": path,
            "undoId": undo_id,
            "nodeCount": stats.total_nodes,
            "edgeCount": stats.total_edges,
            "meta": saved["note"]["meta"],
        }),
    )
}

fn handle_ai_create(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    actor: &str,
    args: Value,
) -> Result<Value> {
    if let Some(dk) = args["docKind"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if !dk.eq_ignore_ascii_case("markdown") {
            return Ok(err_text(
                "create only supports Markdown notes. Use create_html for .html artifacts, create_notebook for .ipynb notebooks, or create_canvas for .canvas boards.",
            ));
        }
    }
    if args.get("html").is_some_and(|v| !v.is_null())
        || args.get("cells").is_some_and(|v| !v.is_null())
        || args.get("nodes").is_some_and(|v| !v.is_null())
        || args.get("edges").is_some_and(|v| !v.is_null())
    {
        return Ok(err_text(
            "create only supports Markdown notes and does not accept 'html', 'cells', 'nodes', or 'edges'. Use create_html, create_notebook, or create_canvas instead.",
        ));
    }
    let title = args["title"].as_str().unwrap_or("Untitled");
    let body = args["body"].as_str().unwrap_or("");
    let raw_in = args["raw"].as_str();
    let mut proposed = raw_in.map(str::to_string).unwrap_or_else(|| {
        if body.is_empty() {
            format!("# {title}\n\n")
        } else {
            body.to_string()
        }
    });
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
    if proposed.len() > MAX_NOTE_BYTES {
        return Ok(err_text("Note exceeds 2 MiB size limit."));
    }

    let doc = parse_doc(&proposed);
    let artifact_type = prop_string(&doc.properties, "artifact_type");
    let link_session = args["linkCurrentSession"].as_bool().unwrap_or(true);

    if effective_confirm(settings, false) {
        let vault = engine.resolve_vault(args["vaultId"].as_str())?;
        let folder = normalize_folder(args["folder"].as_str().unwrap_or(""))?;
        let stem = sanitize_filename(title);
        let rel = allocate_unique_rel_path(engine, &vault, &folder, &stem, "md")?;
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
            link_role: if link_session {
                Some("created".into())
            } else {
                None
            },
            doc_kind: Some("markdown".into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &rel,
            title,
            &summary,
            None,
            Some(&pid),
        );
        let artifact = build_artifact_header(
            &vault.id,
            &rel,
            title,
            "markdown",
            artifact_type.as_deref(),
        );
        return ok_json_with_artifact(
            artifact,
            json!({ "pendingId": pid, "status": "pending_confirmation", "path": rel }),
        );
    }

    let mut create_args = json!({
        "title": title,
        "raw": proposed,
        "docKind": "markdown",
    });
    if let Some(vid) = args["vaultId"].as_str() {
        create_args["vaultId"] = json!(vid);
    }
    if let Some(folder) = args["folder"].as_str() {
        create_args["folder"] = json!(folder);
    }
    if let Some(open_if_exists) = args["openIfExists"].as_bool() {
        create_args["openIfExists"] = json!(open_if_exists);
    }

    match engine.cmd_create(&create_args, actor) {
        Ok(v) => {
            let path = v["note"]["meta"]["path"].as_str().unwrap_or("").to_string();
            let vault_id = v["note"]["meta"]["vaultId"]
                .as_str()
                .unwrap_or("default")
                .to_string();
            let note_title = v["note"]["meta"]["title"]
                .as_str()
                .unwrap_or(title)
                .to_string();
            let undo_id = v["undoId"].as_str();
            if link_session && !path.is_empty() && !sid.is_empty() {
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
                &vault_id,
                &path,
                &note_title,
                &format!("Created note '{note_title}'"),
                undo_id,
                None,
            );
            let artifact = build_artifact_header(
                &vault_id,
                &path,
                &note_title,
                "markdown",
                artifact_type.as_deref(),
            );
            ok_json_with_artifact(artifact, v)
        }
        Err(e) => Ok(err_text(format!("{e:#}"))),
    }
}

fn ensure_markdown_edit_allowed(
    engine: &Engine,
    settings: &NotesSettings,
    access: WriteAccess,
    vault: &VaultConfig,
    path: &str,
    host: &str,
    sid: &str,
) -> Result<std::result::Result<bool, Value>> {
    let is_session_artifact =
        is_session_owned_artifact(engine, settings, &vault.id, path, host, sid)?;
    if access == WriteAccess::ArtifactsOnly && !is_session_artifact {
        let root_folder = artifact_root_folder(settings);
        return Ok(Err(err_text(format!(
            "In plan mode (ArtifactsOnly), you can only edit artifacts created by this session inside '{root_folder}/'."
        ))));
    }
    Ok(Ok(is_session_artifact))
}

fn handle_ai_patch_text(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let raw_path = args["path"].as_str().unwrap_or("");
    if notebook::is_notebook_path(raw_path) {
        return Ok(err_text(
            "patch_text only supports .md notes and .html artifacts. Use update_notebook for .ipynb files.",
        ));
    }
    if canvas::is_canvas_path(raw_path) {
        return Ok(err_text(
            "patch_text only supports .md notes and .html artifacts. Use patch_canvas for .canvas files.",
        ));
    }
    let vault = resolve_edit_vault(engine, settings, access, args["vaultId"].as_str())?;
    let path = ensure_text_note_path(raw_path)?;
    let is_session_artifact = match ensure_markdown_edit_allowed(
        engine, settings, access, &vault, &path, host, sid,
    )? {
        Ok(flag) => flag,
        Err(err_val) => return Ok(err_val),
    };
    let use_confirm = effective_confirm(settings, is_session_artifact);
    let (base_raw, base_etag) =
        load_base_for_ai_edit(engine, host, sid, use_confirm, &vault, &path)?;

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
            return Ok(err_text(format!(
                "Line range {sl}..{el} out of bounds (note has {} lines).",
                lines.len()
            )));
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
            return Ok(err_text(
                "Provide 'edits: [{ oldText, newText }]', 'oldText'/'newText', or 'startLine'/'endLine'/'replacement'.",
            ));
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
                return Ok(err_text(format!(
                    "Edit #{}: could not find target text in {path}. Read the note first with notes_call(action='get').",
                    idx + 1
                )));
            }
            if matches > 1 {
                return Ok(err_text(format!(
                    "Edit #{}: target text matched {matches} times in {path}. Include more surrounding context.",
                    idx + 1
                )));
            }
            next = next.replacen(&norm_target, &norm_rep, 1);
        }
    }

    let summary = args["summary"].as_str().map(str::to_string);
    let mut payload = json!({ "vaultId": vault.id, "path": path, "raw": next });
    if let Some(etag) = base_etag.as_deref().filter(|s| !s.is_empty()) {
        payload["expectedEtag"] = json!(etag);
    }
    if let Some(s) = summary {
        payload["summary"] = json!(s);
    }
    handle_ai_update(engine, host, sid, settings, access, actor, payload)
}

fn handle_ai_update(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let raw_path = args["path"].as_str().unwrap_or("");
    if notebook::is_notebook_path(raw_path) {
        return Ok(err_text(
            "update only supports .md notes and .html artifacts. Use update_notebook for .ipynb files.",
        ));
    }
    if canvas::is_canvas_path(raw_path) {
        return Ok(err_text(
            "update only supports .md notes and .html artifacts. Use patch_canvas for .canvas files.",
        ));
    }
    let vault = resolve_edit_vault(engine, settings, access, args["vaultId"].as_str())?;
    let path = ensure_text_note_path(raw_path)?;
    let is_html = html::is_html_path(&path);
    let doc_kind = if is_html { "html" } else { "markdown" };
    let is_session_artifact = match ensure_markdown_edit_allowed(
        engine, settings, access, &vault, &path, host, sid,
    )? {
        Ok(flag) => flag,
        Err(err_val) => return Ok(err_val),
    };
    let use_confirm = effective_confirm(settings, is_session_artifact);
    // In confirm mode, stack body/properties updates onto this session's active staged proposal (including staged `create`)
    let (base_raw, base_etag) =
        load_base_for_ai_edit(engine, host, sid, use_confirm, &vault, &path)?;

    let proposed = if is_html {
        args["html"]
            .as_str()
            .or_else(|| args["raw"].as_str())
            .or_else(|| args["body"].as_str())
            .map(str::to_string)
            .unwrap_or_else(|| base_raw.clone())
    } else {
        if let Some(props) = args["properties"].as_object() {
            if let Err(msg) = validate_property_keys(props) {
                return Ok(err_text(msg));
            }
        }
        let mut p = if let Some(r) = args["raw"].as_str() {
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
            p = apply_properties(
                &p,
                props,
                args["replaceProperties"].as_bool().unwrap_or(false),
            );
        }
        p
    };
    // Check secrets AFTER merging YAML properties so secrets in properties cannot bypass the guard
    if let Err(e) = check_secret(&proposed) {
        return Ok(e);
    }
    if proposed.len() > MAX_NOTE_BYTES {
        return Ok(err_text("Note exceeds 2 MiB size limit."));
    }

    let fallback_stem = strip_note_ext(path.rsplit('/').next().unwrap_or(&path)).to_string();
    let (title, artifact_type) = if is_html {
        let idx = html::index_html_from_raw_with_times(
            &vault.id,
            &path,
            &proposed,
            proposed.len() as u64,
            now_ms(),
            now_ms(),
            false,
        );
        let at = idx.meta.artifact_type.or_else(|| {
            engine
                .parse_meta_for_path(&vault, &path)
                .and_then(|m| m.artifact_type)
        });
        (idx.meta.title, at)
    } else {
        let doc = parse_doc(&proposed);
        let t = engine
            .parse_meta_for_path(&vault, &path)
            .map(|m| m.title)
            .or_else(|| prop_string(&doc.properties, "title"))
            .unwrap_or(fallback_stem);
        let at = prop_string(&doc.properties, "artifact_type").or_else(|| {
            engine
                .parse_meta_for_path(&vault, &path)
                .and_then(|m| m.artifact_type)
        });
        (t, at)
    };

    if use_confirm {
        // Replace any earlier non-delete pending proposal from the same (host, session) on this note,
        // preserving a staged `create` op (plus link_role/doc_kind) or staged `create_board` asset.
        let existing = find_staged_update(engine, &vault.id, &path, host, sid)?;
        let pid = existing
            .as_ref()
            .map(|pw| pw.pending_id.clone())
            .unwrap_or_else(|| format!("pw-{}", &uuid::Uuid::new_v4().to_string()[..10]));
        let (op, next_base_etag, asset_rel_path, proposed_asset_base64, base_asset_sha256) =
            match existing.as_ref() {
                Some(prev) if prev.op == "create" => {
                    ("create".to_string(), None, None, None, None)
                }
                Some(prev) if prev.op == "create_board" => (
                    "create_board".to_string(),
                    base_etag,
                    prev.asset_rel_path.clone(),
                    prev.proposed_asset_base64.clone(),
                    prev.base_asset_sha256.clone(),
                ),
                _ => ("update".to_string(), base_etag, None, None, None),
            };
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
            base_etag: next_base_etag,
            asset_rel_path,
            proposed_asset_base64,
            base_asset_sha256,
            summary: summary.clone(),
            host_id: host.into(),
            session_id: sid.into(),
            link_role: existing.as_ref().and_then(|pw| pw.link_role.clone()),
            doc_kind: existing
                .as_ref()
                .and_then(|pw| pw.doc_kind.clone())
                .or_else(|| Some(doc_kind.into())),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &path,
            &title,
            &summary,
            None,
            Some(&pid),
        );
        let artifact = build_artifact_header(
            &vault.id,
            &path,
            &title,
            doc_kind,
            artifact_type.as_deref(),
        );
        return ok_json_with_artifact(
            artifact,
            json!({ "pendingId": pid, "status": "pending_confirmation", "path": path }),
        );
    }

    let mut save_args = json!({
        "vaultId": vault.id,
        "path": path,
        "raw": proposed,
    });
    if let Some(exp) = args.get("expectedEtag").filter(|v| !v.is_null()) {
        save_args["expectedEtag"] = exp.clone();
    } else if let Some(etag) = base_etag.as_deref().filter(|s| !s.is_empty()) {
        save_args["expectedEtag"] = json!(etag);
    }
    match engine.cmd_save(&save_args, actor) {
        Ok(v) => {
            let saved_title = v["note"]["meta"]["title"]
                .as_str()
                .unwrap_or(&title)
                .to_string();
            let saved_at = v["note"]["meta"]["artifactType"]
                .as_str()
                .map(str::to_string)
                .or(artifact_type);
            let undo_id = v["undoId"].as_str();
            engine.emit_activity(
                host,
                sid,
                "updated",
                &vault.id,
                &path,
                &saved_title,
                &format!("Updated note '{saved_title}'"),
                undo_id,
                None,
            );
            let artifact = build_artifact_header(
                &vault.id,
                &path,
                &saved_title,
                doc_kind,
                saved_at.as_deref(),
            );
            ok_json_with_artifact(artifact, v)
        }
        Err(e) => Ok(err_text(format!("{e:#}"))),
    }
}

fn handle_ai_append(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let raw_path = args["path"].as_str().unwrap_or("");
    if notebook::is_notebook_path(raw_path) {
        return Ok(err_text(
            "append only supports .md notes. Use update_notebook (insert_cell) for .ipynb files.",
        ));
    }
    let text = args["text"].as_str().unwrap_or("");
    if text.trim().is_empty() {
        return Ok(err_text("Missing non-empty 'text' parameter."));
    }
    if let Err(e) = check_secret(text) {
        return Ok(e);
    }
    let vault = resolve_edit_vault(engine, settings, access, args["vaultId"].as_str())?;
    let path = ensure_markdown_path(raw_path)?;
    let is_session_artifact = match ensure_markdown_edit_allowed(
        engine, settings, access, &vault, &path, host, sid,
    )? {
        Ok(flag) => flag,
        Err(err_val) => return Ok(err_val),
    };
    let use_confirm = effective_confirm(settings, is_session_artifact);
    let (cur, base_etag) = load_base_for_ai_edit(engine, host, sid, use_confirm, &vault, &path)?;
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
    let mut payload = json!({ "vaultId": vault.id, "path": path, "raw": next });
    if let Some(etag) = base_etag.as_deref().filter(|s| !s.is_empty()) {
        payload["expectedEtag"] = json!(etag);
    }
    handle_ai_update(engine, host, sid, settings, access, actor, payload)
}

fn handle_ai_toggle_check(
    engine: &Engine,
    host: &str,
    sid: &str,
    settings: &NotesSettings,
    access: WriteAccess,
    actor: &str,
    args: Value,
) -> Result<Value> {
    let vault = resolve_edit_vault(engine, settings, access, args["vaultId"].as_str())?;
    let path = ensure_markdown_path(args["path"].as_str().unwrap_or(""))?;
    let is_session_artifact = match ensure_markdown_edit_allowed(
        engine, settings, access, &vault, &path, host, sid,
    )? {
        Ok(flag) => flag,
        Err(err_val) => return Ok(err_val),
    };
    let checked = args["checked"].as_bool().unwrap_or(true);
    let use_confirm = effective_confirm(settings, is_session_artifact);
    let (cur, base_etag) = load_base_for_ai_edit(engine, host, sid, use_confirm, &vault, &path)?;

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
    let mut payload = json!({ "vaultId": vault.id, "path": path, "raw": next });
    if let Some(etag) = base_etag.as_deref().filter(|s| !s.is_empty()) {
        payload["expectedEtag"] = json!(etag);
    }
    handle_ai_update(engine, host, sid, settings, access, actor, payload)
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
    let path = ensure_note_path(args["path"].as_str().unwrap_or(""))?;
    if path
        .split('/')
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case(".trash"))
    {
        return Ok(err_text(
            "AI sessions cannot permanently delete notes inside .trash/.",
        ));
    }
    let (_, disk_etag) = engine.get_raw_file_with_etag(&vault, &path)?;
    let title = engine
        .parse_meta_for_path(&vault, &path)
        .map(|m| m.title)
        .unwrap_or_else(|| path.clone());
    let doc_kind = if notebook::is_notebook_path(&path) {
        "notebook"
    } else if html::is_html_path(&path) {
        "html"
    } else if canvas::is_canvas_path(&path) {
        "canvas"
    } else {
        "markdown"
    };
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
            link_role: None,
            doc_kind: Some(doc_kind.into()),
            created_at: now_ms(),
        })?;
        engine.emit_activity(
            host,
            sid,
            "pending_write",
            &vault.id,
            &path,
            &title,
            &summary,
            None,
            Some(&pid),
        );
        return Ok(ok_text(
            json!({ "pendingId": pid, "status": "pending_confirmation", "path": path }).to_string(),
        ));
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

fn insert_board_markdown(
    base: &str,
    markdown: &str,
    heading: Option<&str>,
    insert_after: Option<&str>,
) -> Result<String> {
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
            anyhow::bail!(
                "insertAfter anchor matched {matches} times; provide more surrounding context."
            );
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
    access: WriteAccess,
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

    // 1. Resolve vault, enforce ArtifactsOnly ownership, check lock & read current board (or staged proposal)
    let eng_prep = engine.clone();
    let vault_id_arg = args["vaultId"].as_str().map(str::to_string);
    let rel_ref_c = rel_ref.clone();
    let note_path_c = note_path_opt.clone();
    let host_c = host.to_string();
    let sid_c = sid.to_string();
    let settings_c = settings.clone();

    let (vault, canonical_rel, source_b64, disk_sha, existing_pending_id, confirm_mode) =
        tokio::task::spawn_blocking(
            move || -> Result<(VaultConfig, String, String, String, Option<String>, bool)> {
                let vault =
                    resolve_edit_vault(&eng_prep, &settings_c, access, vault_id_arg.as_deref())?;
                let (canonical_rel, _, disk_bytes, _) =
                    resolve_existing_image_asset(&vault, note_path_c.as_deref(), &rel_ref_c)?;
                let is_session_artifact = match note_path_c.as_deref() {
                    Some(np) => {
                        is_session_owned_artifact(&eng_prep, &settings_c, &vault.id, np, &host_c, &sid_c)?
                    }
                    None => false,
                };
                if access == WriteAccess::ArtifactsOnly {
                    let Some(np) = note_path_c.as_deref() else {
                        anyhow::bail!(
                            "In plan mode (ArtifactsOnly), patch_board requires 'notePath' pointing to an artifact created by this session."
                        );
                    };
                    if !is_session_artifact {
                        let root_folder = artifact_root_folder(&settings_c);
                        anyhow::bail!(
                            "In plan mode (ArtifactsOnly), patch_board is only allowed on whiteboards embedded in artifacts created by this session inside '{root_folder}/'."
                        );
                    }
                    // Verify that this board asset is actually embedded inside the session-owned artifact note
                    let (note_raw, _) = load_base_for_ai_edit(
                        &eng_prep,
                        &host_c,
                        &sid_c,
                        true,
                        &vault,
                        np,
                    )?;
                    let refs = parse_image_refs(&note_raw);
                    let embedded = refs.iter().any(|r| {
                        resolve_existing_image_asset(&vault, Some(np), r)
                            .map(|(c, _, _, _)| c.eq_ignore_ascii_case(&canonical_rel))
                            .unwrap_or(false)
                    });
                    if !embedded {
                        anyhow::bail!(
                            "Whiteboard '{canonical_rel}' is not embedded in artifact '{np}'."
                        );
                    }
                    if !eng_prep.is_board_created_by_session(
                        &vault.id,
                        np,
                        &canonical_rel,
                        &host_c,
                        &sid_c,
                    )? {
                        anyhow::bail!(
                            "In plan mode (ArtifactsOnly), patch_board is only allowed on whiteboards created by this session."
                        );
                    }
                }
                let confirm_mode = effective_confirm(&settings_c, is_session_artifact);
                // Confirm existing file is a valid Excalidraw PNG before requesting UI render
                board::decode_excalidraw_png(&disk_bytes)?;
                if eng_prep.is_board_locked(&vault.id, &canonical_rel) {
                    anyhow::bail!(
                        "Whiteboard '{canonical_rel}' is currently open in the Excalidraw editor; ask the user to close it before applying AI edits."
                    );
                }
                let disk_sha = Engine::bytes_sha256_hex(&disk_bytes);
                if confirm_mode {
                    if let Some(staged) =
                        find_staged_board_patch(&eng_prep, &vault.id, &canonical_rel, &host_c, &sid_c)?
                    {
                        if let Some(staged_b64) = staged.proposed_asset_base64 {
                            return Ok((
                                vault,
                                canonical_rel,
                                staged_b64,
                                staged.base_asset_sha256.unwrap_or(disk_sha),
                                Some(staged.pending_id),
                                confirm_mode,
                            ));
                        }
                    }
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&disk_bytes);
                Ok((vault, canonical_rel, b64, disk_sha, None, confirm_mode))
            },
        )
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

    let display_path = note_path_opt
        .clone()
        .unwrap_or_else(|| canonical_rel.clone());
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
                link_role: None,
                doc_kind: None,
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
    access: WriteAccess,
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

    let (vault, asset_rel, base_note_opt, existing_pending_id, confirm_mode) =
        tokio::task::spawn_blocking(
            move || -> Result<(VaultConfig, String, Option<(String, Option<String>)>, Option<String>, bool)> {
                let vault =
                    resolve_edit_vault(&eng_prep, &settings_c, access, vault_id_arg.as_deref())?;
                let is_session_artifact = match note_path_c.as_deref() {
                    Some(np) => {
                        is_session_owned_artifact(&eng_prep, &settings_c, &vault.id, np, &host_c, &sid_c)?
                    }
                    None => false,
                };
                if access == WriteAccess::ArtifactsOnly {
                    if note_path_c.is_none() {
                        anyhow::bail!(
                            "In plan mode (ArtifactsOnly), create_board requires 'notePath' pointing to an artifact created by this session."
                        );
                    }
                    if !is_session_artifact {
                        let root_folder = artifact_root_folder(&settings_c);
                        anyhow::bail!(
                            "In plan mode (ArtifactsOnly), create_board is only allowed on artifacts created by this session inside '{root_folder}/'."
                        );
                    }
                }
                let confirm_mode = effective_confirm(&settings_c, is_session_artifact);
                let mut existing_pid: Option<String> = None;
                let base_note = if let Some(ref np) = note_path_c {
                    if confirm_mode {
                        if let Some(prev) = find_staged_update(&eng_prep, &vault.id, np, &host_c, &sid_c)? {
                            if prev.op == "create" {
                                anyhow::bail!(
                                    "Note '{np}' is awaiting initial creation confirmation; accept it before embedding a new whiteboard."
                                );
                            }
                            if prev.op == "create_board" && prev.proposed_asset_base64.is_some() {
                                anyhow::bail!(
                                    "Note '{np}' already has a pending whiteboard creation awaiting user confirmation; ask the user to accept or discard it before creating another whiteboard in the same note."
                                );
                            }
                            existing_pid = Some(prev.pending_id);
                        }
                    }
                    Some(load_base_for_ai_edit(
                        &eng_prep,
                        &host_c,
                        &sid_c,
                        confirm_mode,
                        &vault,
                        np,
                    )?)
                } else {
                    None
                };
                let asset_rel = allocate_board_rel_path(&vault, filename_hint.as_deref());
                Ok((vault, asset_rel, base_note, existing_pid, confirm_mode))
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
        (Some(updated), etag)
    } else {
        (None, None)
    };

    let display_path = note_path_opt
        .clone()
        .unwrap_or_else(|| asset_rel.clone());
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
                link_role: None,
                doc_kind: Some("markdown".into()),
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
        eng_commit.record_session_board_creation(&vault_c.id, &asset_rel_c, &host_owned, &sid_owned);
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
