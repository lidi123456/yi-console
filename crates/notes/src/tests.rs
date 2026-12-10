use crate::markdown::{
    apply_properties, count_checks, detect_secret, parse_doc, parse_inline_tags, parse_outline,
    parse_wikilinks, rewrite_wikilinks, toggle_check_at_line, toggle_check_by_text,
};
use crate::vault::{resolve_in_vault, VaultIndex};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tempfile::TempDir;
use yi_client::ClientHub;

#[test]
fn lossless_frontmatter_preserves_custom_keys_and_comments() {
    let raw = "---\n# Obsidian custom metadata\ncssclasses:\n  - wide\nstatus: todo\nauthor: alice\ntags:\n  - feat\n---\n# Title\n\nBody text.\n";
    let mut patch = Map::new();
    patch.insert("status".into(), json!("in_progress"));
    patch.insert("priority".into(), json!("high"));
    let updated = apply_properties(raw, &patch, false);

    assert!(updated.contains("# Obsidian custom metadata"));
    assert!(updated.contains("cssclasses:\n  - wide"));
    assert!(updated.contains("author: alice"));
    assert!(updated.contains("status: in_progress"));
    assert!(updated.contains("priority: high"));
    assert!(updated.ends_with("# Title\n\nBody text.\n"));

    // Deleting a key via Null removes only that key
    let mut del = Map::new();
    del.insert("priority".into(), Value::Null);
    let after_del = apply_properties(&updated, &del, false);
    assert!(!after_del.contains("priority:"));
    assert!(after_del.contains("author: alice"));
}

#[test]
fn parses_wikilinks_outline_tags_and_checkboxes_ignoring_code_blocks() {
    let raw = "---\ntags: [spec]\n---\n# Heading One\n\nSee [[Target Note]] and [[Sub/Doc|Alias]] and [[Other#Sec]].\nInline #bug and #\u{8bbe}\u{8ba1} but not #2563eb.\n\n```md\n# Fake Heading\n[[Fake Link]]\n- [ ] Fake checkbox\n#faketag\n```\n\n## Checklist\n- [x] Done item\n- [ ] Open item\n";
    let doc = parse_doc(raw);
    assert_eq!(doc.frontmatter_lines, 3);

    let outline = parse_outline(&doc.body, doc.frontmatter_lines);
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].text, "Heading One");
    assert_eq!(outline[0].line, 4);
    assert_eq!(outline[1].text, "Checklist");

    let links = parse_wikilinks(&doc.body, doc.frontmatter_lines);
    assert_eq!(links.len(), 3);
    assert_eq!(links[0].target, "Target Note");
    assert_eq!(links[1].alias.as_deref(), Some("Alias"));
    assert_eq!(links[2].heading.as_deref(), Some("Sec"));

    let tags = parse_inline_tags(&doc.body);
    assert_eq!(tags, vec!["bug", "\u{8bbe}\u{8ba1}"]);

    assert_eq!(count_checks(&doc.body), (1, 2));

    let (toggled, line_no) = toggle_check_by_text(raw, "Open item", true).unwrap();
    assert!(toggled.contains("- [x] Open item"));
    let untoggled = toggle_check_at_line(&toggled, line_no, false).unwrap();
    assert!(untoggled.contains("- [ ] Open item"));
}

#[test]
fn rewrites_wikilinks_on_rename() {
    let raw = "Link [[Old Name]] and [[Old Name|My Alias]] and [[Old Name#Part 1]] and `[[Old Name]]`.\n";
    let res = rewrite_wikilinks(raw, "Old Name.md", "New Name.md").unwrap();
    assert_eq!(
        res,
        "Link [[New Name]] and [[New Name|My Alias]] and [[New Name#Part 1]] and `[[Old Name]]`.\n"
    );
}

#[test]
fn rejects_path_escape_and_secrets() {
    let tmp = TempDir::new().unwrap();
    assert!(resolve_in_vault(tmp.path(), "../escape.md", false).is_err());
    assert!(resolve_in_vault(tmp.path(), "/etc/passwd", false).is_err());
    assert!(resolve_in_vault(tmp.path(), ".obsidian/app.json", false).is_err());
    assert!(resolve_in_vault(tmp.path(), "ok/note.md", false).is_ok());

    assert!(detect_secret("api_key = sk-ant-1234567890abcdefghij").is_some());
    assert!(detect_secret("api_key = your_api_key_here").is_none());
}

#[tokio::test]
async fn end_to_end_vault_sidecar_links_conflicts_and_mcp() {
    let tmp = TempDir::new().unwrap();
    let obs_dir = tmp.path().join("my-obsidian");
    std::fs::create_dir_all(obs_dir.join(".obsidian")).unwrap();
    std::fs::write(
        obs_dir.join(".obsidian/app.json"),
        r#"{"attachmentFolderPath": "assets"}"#,
    )
    .unwrap();
    std::fs::write(
        obs_dir.join("Existing.md"),
        "---\ncustom_field: keep_me\n---\n# Existing\n\nLinks to [[Design Spec]].\n",
    )
    .unwrap();

    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(|_| {}),
    );
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // Mount external Obsidian vault
    let added = notes
        .engine
        .command(
            "notes.vaults.add",
            json!({ "name": "Obsidian", "rootPath": obs_dir.to_string_lossy() }),
        )
        .await
        .unwrap();
    let vid = added["id"].as_str().unwrap().to_string();
    assert_eq!(added["isObsidian"], true);
    assert_eq!(added["attachmentFolder"], "assets");

    // Create a note linked by Existing.md
    let created = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": vid,
                "title": "Design Spec",
                "body": "# Design Spec\n\n- [ ] Ship live preview\n",
                "properties": { "status": "todo", "tags": ["\u{9700}\u{6c42}"] }
            }),
        )
        .await
        .unwrap();
    let path = created["note"]["meta"]["path"].as_str().unwrap().to_string();
    let etag = created["note"]["meta"]["etag"].as_str().unwrap().to_string();

    // Verify backlink from Existing.md -> Design Spec.md
    let detail = notes
        .engine
        .command("notes.get", json!({ "vaultId": vid, "path": path }))
        .await
        .unwrap();
    assert_eq!(detail["backlinks"].as_array().unwrap().len(), 1);
    assert_eq!(detail["backlinks"][0]["sourcePath"], "Existing.md");

    // Verify sidecar session link does NOT pollute .md file
    notes
        .engine
        .command(
            "notes.links.add",
            json!({ "vaultId": vid, "path": path, "hostId": "local", "sessionId": "s-123", "role": "implement" }),
        )
        .await
        .unwrap();
    let disk_content = std::fs::read_to_string(obs_dir.join(&path)).unwrap();
    assert!(!disk_content.contains("s-123"));

    // Verify optimistic concurrency conflict detection
    let conflict = notes
        .engine
        .command(
            "notes.save",
            json!({ "vaultId": vid, "path": path, "body": "stale", "expectedEtag": "0:deadbeef" }),
        )
        .await;
    assert!(conflict.is_err());

    // Valid save updates cleanly
    let saved = notes
        .engine
        .command(
            "notes.save",
            json!({ "vaultId": vid, "path": path, "expectedEtag": etag, "properties": { "status": "in_progress" } }),
        )
        .await
        .unwrap();
    assert_eq!(saved["note"]["meta"]["status"], "in_progress");

    // Verify CJK search
    let search = notes
        .engine
        .command("notes.search", json!({ "vaultId": vid, "query": "\u{9700}\u{6c42}" }))
        .await
        .unwrap();
    assert_eq!(search["hits"].as_array().unwrap().len(), 1);

    // Verify yi_notes MCP: direct append + checkbox toggle + secret rejection
    let mcp_res = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-123",
            "tool": "notes_call",
            "arguments": {
                "action": "toggle_check",
                "args": { "vaultId": vid, "path": path, "matchText": "live preview", "checked": true }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(mcp_res["isError"], false);
    assert!(std::fs::read_to_string(obs_dir.join(&path)).unwrap().contains("- [x] Ship live preview"));

    // Secret blocked via MCP
    let secret_res = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-123",
            "tool": "notes_call",
            "arguments": {
                "action": "append",
                "args": { "vaultId": vid, "path": path, "text": "ghp_1234567890abcdefghijklmnop" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(secret_res["isError"], true);

    // Confirm policy queues pending write instead of mutating disk immediately
    notes
        .engine
        .command("notes.settings.set", json!({ "writePolicy": "confirm" }))
        .await
        .unwrap();
    let pending_res = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-123",
            "tool": "notes_call",
            "arguments": {
                "action": "append",
                "args": { "vaultId": vid, "path": path, "text": "Pending paragraph" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(pending_res["isError"], false);
    assert!(!std::fs::read_to_string(obs_dir.join(&path)).unwrap().contains("Pending paragraph"));
    let boot = notes.engine.command("notes.bootstrap", json!({})).await.unwrap();
    let pid = boot["pending"][0]["pendingId"].as_str().unwrap().to_string();
    notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid, "approve": true }))
        .await
        .unwrap();
    assert!(std::fs::read_to_string(obs_dir.join(&path)).unwrap().contains("Pending paragraph"));

    // Per-session policy override + surgical patch_text (confirm stacks cleanly, direct applies immediately)
    notes
        .engine
        .command(
            "notes.sessionPolicy.set",
            json!({ "hostId": "local", "sessionId": "s-copilot", "policy": "confirm" }),
        )
        .await
        .unwrap();
    let patch_res = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-copilot",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_text",
                "args": {
                    "vaultId": vid,
                    "path": path,
                    "edits": [{ "oldText": "Pending paragraph", "newText": "Refined paragraph" }],
                    "summary": "Refine paragraph via copilot"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(patch_res["isError"], false);
    assert!(std::fs::read_to_string(obs_dir.join(&path)).unwrap().contains("Pending paragraph"));
    let pend = notes.engine.command("notes.pending.list", json!({ "vaultId": vid, "path": path })).await.unwrap();
    let pid2 = pend["pending"][0]["pendingId"].as_str().unwrap().to_string();
    notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid2, "approve": true }))
        .await
        .unwrap();
    assert!(std::fs::read_to_string(obs_dir.join(&path)).unwrap().contains("Refined paragraph"));

    // External index fingerprint helper works cleanly
    let fp = VaultIndex::disk_fingerprint(&serde_json::from_value(added).unwrap());
    assert!(fp.contains_key("Existing.md"));
}

#[tokio::test]
async fn excalidraw_png_upload_and_inplace_overwrite() {
    use base64::Engine as _;
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(|_| {}),
    );
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // Minimal valid PNG header + distinct payload bytes for v1 and v2
    let mut png_v1 = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x01];
    png_v1.extend_from_slice(b"v1-excalidraw-scene");
    let mut png_v2 = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x02];
    png_v2.extend_from_slice(b"v2-excalidraw-updated");

    let b64_v1 = base64::engine::general_purpose::STANDARD.encode(&png_v1);
    let b64_v2 = base64::engine::general_purpose::STANDARD.encode(&png_v2);

    // 1. Create a new .excalidraw.png asset
    let up1 = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({
                "vaultId": "default",
                "filename": "architecture.excalidraw.png",
                "dataBase64": b64_v1,
            }),
        )
        .await
        .unwrap();
    let rel = up1["relPath"].as_str().unwrap().to_string();
    assert!(rel.starts_with("attachments/architecture-"), "unexpected relPath: {rel}");
    assert!(rel.ends_with(".excalidraw.png"), "must preserve .excalidraw.png suffix: {rel}");
    assert_eq!(up1["mimeType"], "image/png");
    assert_eq!(up1["overwritten"], false);
    assert_eq!(up1["markdown"], format!("![Whiteboard]({rel})"));

    // 2. Read back v1 bytes via notes.asset
    let read1 = notes
        .engine
        .command("notes.asset", json!({ "vaultId": "default", "relPath": rel }))
        .await
        .unwrap();
    assert_eq!(read1["mimeType"], "image/png");
    assert_eq!(read1["dataBase64"], b64_v1);

    // 3. Overwrite the same .excalidraw.png file in place
    let up2 = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({
                "vaultId": "default",
                "overwritePath": rel,
                "dataBase64": b64_v2,
            }),
        )
        .await
        .unwrap();
    assert_eq!(up2["relPath"], rel);
    assert_eq!(up2["overwritten"], true);

    let read2 = notes
        .engine
        .command("notes.asset", json!({ "vaultId": "default", "relPath": rel }))
        .await
        .unwrap();
    assert_eq!(read2["dataBase64"], b64_v2);

    // 4. Reject path traversal on overwritePath
    let escape = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({
                "vaultId": "default",
                "overwritePath": "../escape.excalidraw.png",
                "dataBase64": b64_v2,
            }),
        )
        .await;
    assert!(escape.is_err());

    // 5. Reject overwriting a non-image `.md` file with PNG bytes
    let md_overwrite = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({
                "vaultId": "default",
                "overwritePath": "Welcome.md",
                "dataBase64": b64_v2,
            }),
        )
        .await;
    assert!(md_overwrite.is_err());

    // 6. Subfolder note referencing `../attachments/...` reads and overwrites cleanly
    let rel_from_sub = format!("../{rel}");
    let read_sub = notes
        .engine
        .command(
            "notes.asset",
            json!({ "vaultId": "default", "notePath": "Folder/SubNote.md", "relPath": rel_from_sub }),
        )
        .await
        .unwrap();
    assert_eq!(read_sub["dataBase64"], b64_v2);

    let mut png_v3 = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x03];
    png_v3.extend_from_slice(b"v3-from-subfolder");
    let b64_v3 = base64::engine::general_purpose::STANDARD.encode(&png_v3);
    let up3 = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({
                "vaultId": "default",
                "notePath": "Folder/SubNote.md",
                "overwritePath": rel_from_sub,
                "dataBase64": b64_v3,
            }),
        )
        .await
        .unwrap();
    assert_eq!(up3["relPath"], rel);
    assert_eq!(up3["overwritten"], true);
    let read3 = notes
        .engine
        .command("notes.asset", json!({ "vaultId": "default", "relPath": rel }))
        .await
        .unwrap();
    assert_eq!(read3["dataBase64"], b64_v3);
}

#[test]
fn yaml_escapes_block_scalars_keys_and_wikilink_edge_cases() {
    // 1. Literal `\n` (encoded as `\\n`) roundtrips cleanly without turning into a newline
    let mut patch = Map::new();
    patch.insert("pattern".into(), json!(r"foo\nbar"));
    patch.insert("num_str".into(), json!("123"));
    patch.insert("bool_str".into(), json!("True"));
    let patched = apply_properties("# Body\n", &patch, false);
    let doc = parse_doc(&patched);
    assert_eq!(doc.properties["pattern"], json!(r"foo\nbar"));
    assert_eq!(doc.properties["num_str"], json!("123"));
    assert_eq!(doc.properties["bool_str"], json!("True"));

    // 2. Invalid YAML keys are rejected
    assert!(!crate::markdown::is_valid_yaml_key("bad\nkey"));
    assert!(!crate::markdown::is_valid_yaml_key("---"));
    assert!(!crate::markdown::is_valid_yaml_key("a:b"));
    assert!(crate::markdown::is_valid_yaml_key("custom_key-1"));

    // 3. Block scalar deletion removes indented body lines, and list updates preserve trailing comments
    let src = "---\ndesc: |\n  line one\n  line two\ntags:\n  - alpha\n# comment before next key\nauthor: alice\n---\n# Title\n";
    let mut upd = Map::new();
    upd.insert("desc".into(), Value::Null);
    upd.insert("tags".into(), json!(["alpha", "beta"]));
    let out = apply_properties(src, &upd, false);
    assert!(!out.contains("line one"), "orphaned block scalar line left behind:\n{out}");
    assert!(out.contains("# comment before next key"), "trailing comment lost:\n{out}");
    assert!(out.contains("author: alice"), "subsequent key lost:\n{out}");

    // 4. Moving across folders with same basename does NOT rewrite `[[Spec]]`; multi-backticks & frontmatter untouched
    let same_base = "---\nref: \"[[Spec]]\"\n---\nSee [[Spec]] and ``[[A/Spec]]``.\n";
    assert!(rewrite_wikilinks(same_base, "A/Spec.md", "B/Spec.md").is_none());
    let renamed = rewrite_wikilinks(same_base, "A/Spec.md", "A/SpecV2.md").unwrap();
    assert!(renamed.contains("ref: \"[[Spec]]\""), "frontmatter should stay untouched:\n{renamed}");
    assert!(renamed.contains("See [[SpecV2]]"), "body wikilink should update:\n{renamed}");
    assert!(renamed.contains("``[[A/Spec]]``"), "multi-backtick inline code should stay untouched:\n{renamed}");
}

#[tokio::test]
async fn security_mcp_confirm_stacking_etag_undo_and_todos_consistency() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();
    let def_vault = notes.engine.resolve_vault(None).unwrap();
    let root = std::path::Path::new(&def_vault.root_path);

    // 1. Non-.md files (e.g. .env) cannot be read, saved, or deleted through notes API
    std::fs::write(root.join(".env"), "SECRET=abc").unwrap();
    assert!(notes.engine.command("notes.get", json!({ "path": ".env" })).await.is_err());
    assert!(notes.engine.command("notes.save", json!({ "path": ".env", "raw": "x" })).await.is_err());
    assert!(notes.engine.command("notes.delete", json!({ "path": ".env" })).await.is_err());

    // 2. Create active & done notes; verify `todosOnly` matches `counts.todos`
    let n1 = notes
        .engine
        .command("notes.create", json!({ "title": "Task Active", "body": "# Task Active\n\n- [ ] step 1\n", "properties": { "status": "todo" } }))
        .await
        .unwrap();
    let _n2 = notes
        .engine
        .command("notes.create", json!({ "title": "Task Done", "body": "# Task Done\n", "properties": { "status": "done" } }))
        .await
        .unwrap();
    let listed = notes.engine.command("notes.list", json!({ "todosOnly": true })).await.unwrap();
    assert_eq!(listed["counts"]["todos"], 1);
    assert_eq!(listed["notes"].as_array().unwrap().len(), 1);
    assert_eq!(listed["notes"][0]["title"], "Task Active");

    let path = n1["note"]["meta"]["path"].as_str().unwrap().to_string();

    // 3. Link & unlink by id works cleanly, and empty title snapshot does not clobber existing title
    let link = notes
        .engine
        .command("notes.links.add", json!({ "path": path, "hostId": "local", "sessionId": "s-1", "title": "Initial Title", "tool": "claude" }))
        .await
        .unwrap();
    notes.engine.observe("local", "session.updated", &json!({ "session": { "id": "s-1", "title": "", "tool": "claude" } }));
    let links_after = notes.engine.command("notes.links.list", json!({ "path": path })).await.unwrap();
    assert_eq!(links_after["links"][0]["titleSnapshot"], "Initial Title");
    let unlinked = notes.engine.command("notes.links.remove", json!({ "id": link["id"] })).await.unwrap();
    assert_eq!(unlinked["removed"], true);

    // 4. Confirm mode: daily queues pending, property secrets blocked, patch+append+toggle_check stack,
    //    Etag conflict preserves pending write, and AI cannot delete `.trash/`
    notes.engine.command("notes.settings.set", json!({ "writePolicy": "confirm" })).await.unwrap();
    let daily_mcp = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({ "sessionId": "s-2", "tool": "notes_call", "arguments": { "action": "daily", "args": { "date": "2026-12-04" } } }),
    )
    .await
    .unwrap();
    assert_eq!(daily_mcp["isError"], false);
    assert!(daily_mcp["content"][0]["text"].as_str().unwrap().contains("pending_confirmation"));
    assert!(!root.join("Daily/2026-12-04.md").exists());

    let prop_secret = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-2",
            "tool": "notes_call",
            "arguments": {
                "action": "create",
                "args": { "title": "Leaky", "body": "clean", "properties": { "token": "ghp_1234567890abcdefghijklmno" } }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(prop_secret["isError"], true);

    // Stack patch_text -> append -> toggle_check -> update(properties-only) in confirm mode
    let r1 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({ "sessionId": "s-2", "tool": "notes_call", "arguments": { "action": "patch_text", "args": { "path": path, "oldText": "step 1", "newText": "step 1 refined" } } }),
    ).await.unwrap();
    assert_eq!(r1["isError"], false);
    let r2 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({ "sessionId": "s-2", "tool": "notes_call", "arguments": { "action": "append", "args": { "path": path, "text": "Appended note" } } }),
    ).await.unwrap();
    assert_eq!(r2["isError"], false);
    let r3 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({ "sessionId": "s-2", "tool": "notes_call", "arguments": { "action": "toggle_check", "args": { "path": path, "matchText": "step 1 refined", "checked": true } } }),
    ).await.unwrap();
    assert_eq!(r3["isError"], false);
    let r4 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({ "sessionId": "s-2", "tool": "notes_call", "arguments": { "action": "update", "args": { "path": path, "properties": { "priority": "high" } } } }),
    ).await.unwrap();
    assert_eq!(r4["isError"], false);

    let pends = notes.engine.command("notes.pending.list", json!({ "path": path })).await.unwrap();
    let pw = &pends["pending"][0];
    let pid = pw["pendingId"].as_str().unwrap().to_string();
    let staged = pw["proposedRaw"].as_str().unwrap();
    assert!(staged.contains("priority: high"), "stacked update(properties) missing:\n{staged}");
    assert!(staged.contains("- [x] step 1 refined"), "stacked patch+toggle missing after update(properties):\n{staged}");
    assert!(staged.contains("Appended note"), "stacked append missing after update(properties):\n{staged}");

    // External edit creates Etag conflict on resolvePending without deleting the pending proposal
    let cur_disk = std::fs::read_to_string(root.join(&path)).unwrap();
    std::fs::write(root.join(&path), format!("{cur_disk}\nExternal edit\n")).unwrap();
    let conflict_res = notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid, "approve": true }))
        .await;
    assert!(conflict_res.is_err());
    // Pending proposal MUST still exist after failed resolve
    let still_there = notes.engine.command("notes.pending.list", json!({ "path": path })).await.unwrap();
    assert_eq!(still_there["pending"].as_array().unwrap().len(), 1);
    // Resolving with explicit editedRaw + force succeeds and clears pending
    notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid, "approve": true, "editedRaw": staged, "force": true }))
        .await
        .unwrap();
    assert_eq!(notes.engine.command("notes.pending.list", json!({ "path": path })).await.unwrap()["pending"].as_array().unwrap().len(), 0);

    // 5. Soft-delete then undo cleans up the `.trash/` copy; AI delete of `.trash/` is blocked
    let del = notes.engine.command("notes.delete", json!({ "path": path })).await.unwrap();
    let uid = del["undoId"].as_str().unwrap().to_string();
    assert!(root.join(".trash").join(&path).exists());
    let ai_trash_del = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({ "sessionId": "s-2", "tool": "notes_call", "arguments": { "action": "delete", "args": { "path": format!(".trash/{path}") } } }),
    ).await.unwrap();
    assert_eq!(ai_trash_del["isError"], true);
    notes.engine.command("notes.undo", json!({ "undoId": uid })).await.unwrap();
    assert!(root.join(&path).exists());
    assert!(!root.join(".trash").join(&path).exists(), "trash backup should be cleaned on undo");

    // 6. Blank notes omit redundant `# Title`; history.list + history.restore persist across rename
    let blank = notes.engine.command("notes.create", json!({ "title": "Clean Blank" })).await.unwrap();
    let blank_path = blank["note"]["meta"]["path"].as_str().unwrap().to_string();
    assert_eq!(blank["note"]["raw"].as_str().unwrap(), "", "blank note should not inject duplicate # H1");
    notes
        .engine
        .command("notes.save", json!({ "path": blank_path, "raw": "Version 1\n" }))
        .await
        .unwrap();
    // Use an AI actor write so it creates a distinct snapshot immediately without waiting 15s
    notes
        .engine
        .cmd_save(&json!({ "path": blank_path, "raw": "Version 2\n" }), "ai:local:s-2")
        .unwrap();
    let ren = notes
        .engine
        .command("notes.rename", json!({ "fromPath": blank_path, "toPath": "Clean Blank Renamed.md" }))
        .await
        .unwrap();
    let ren_path = ren["note"]["meta"]["path"].as_str().unwrap().to_string();
    let hist = notes
        .engine
        .command("notes.history.list", json!({ "path": ren_path }))
        .await
        .unwrap();
    let entries = hist["entries"].as_array().unwrap();
    assert!(entries.len() >= 2, "expected version history to survive rename: {entries:?}");
    let v1_snap = entries.iter().find(|e| e["preview"].as_str().unwrap_or("").contains("Version 1")).unwrap();
    let restored = notes
        .engine
        .command("notes.history.restore", json!({ "undoId": v1_snap["undoId"] }))
        .await
        .unwrap();
    assert_eq!(restored["note"]["raw"].as_str().unwrap(), "Version 1\n");
}

#[test]
fn parses_local_image_refs_and_skips_code_and_remote_urls() {
    let md = "\
# Shots

![first](attachments/shot-1.png)
![spaced](<attachments/my shot.webp>)
![titled](attachments/board.excalidraw.png \"Whiteboard\")
![frag](attachments/photo.jpg#center)
![[attachments/wiki-img.gif|320]]
![[shot-1.png]]
![dup](attachments/shot-1.png)
![remote](https://example.com/a.png)
![inline](data:image/png;base64,AAAA)
![[Other Note]]
`![code](attachments/in-code.png)`

```md
![fenced](attachments/in-fence.png)
![[attachments/in-fence-2.png]]
```
";
    let refs = crate::markdown::parse_image_refs(md);
    assert_eq!(
        refs,
        vec![
            "attachments/shot-1.png",
            "attachments/my shot.webp",
            "attachments/board.excalidraw.png",
            "attachments/photo.jpg",
            "attachments/wiki-img.gif",
            "shot-1.png",
        ]
    );
}

#[tokio::test]
async fn folder_create_empty_folders_and_mcp_get_asset() {
    use base64::Engine as _;
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // 1. Create empty folder and nested empty subfolder
    let f1 = notes
        .engine
        .command("notes.folder.create", json!({ "vaultId": "default", "path": "Projects/Alpha" }))
        .await
        .unwrap();
    assert_eq!(f1["folder"], "Projects/Alpha");
    assert_eq!(f1["created"], true);

    // Re-creating same folder is idempotent
    let f1_again = notes
        .engine
        .command("notes.folder.create", json!({ "vaultId": "default", "path": "Projects/Alpha" }))
        .await
        .unwrap();
    assert_eq!(f1_again["created"], false);

    // Reject hidden or escaping folder paths
    assert!(notes.engine.command("notes.folder.create", json!({ "path": ".secret" })).await.is_err());
    assert!(notes.engine.command("notes.folder.create", json!({ "path": "../escape" })).await.is_err());

    // Empty folders appear in notes.list folders tree with noteCount == 0
    let listed = notes.engine.command("notes.list", json!({ "vaultId": "default" })).await.unwrap();
    let folders = listed["folders"].as_array().unwrap();
    let proj = folders.iter().find(|f| f["path"] == "Projects").expect("Projects folder missing");
    assert_eq!(proj["noteCount"], 0);
    let alpha = proj["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "Projects/Alpha")
        .expect("Projects/Alpha child missing");
    assert_eq!(alpha["noteCount"], 0);

    // 2. Upload an image and create a note embedding it (attachments dir must NOT appear as empty folder)
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x01];
    png.extend_from_slice(b"mcp-visual-payload");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    let up = notes
        .engine
        .command("notes.uploadAsset", json!({ "vaultId": "default", "filename": "diagram.png", "dataBase64": b64 }))
        .await
        .unwrap();
    let rel_img = up["relPath"].as_str().unwrap().to_string();

    let listed2 = notes.engine.command("notes.list", json!({ "vaultId": "default" })).await.unwrap();
    assert!(
        !listed2["folders"].as_array().unwrap().iter().any(|f| f["path"] == "attachments"),
        "attachments folder should not appear as a user folder"
    );

    let created = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "folder": "Projects/Alpha",
                "title": "Visual Spec",
                "body": format!("# Visual Spec\n\n![Flow](../../{rel_img})\n"),
            }),
        )
        .await
        .unwrap();
    let note_path = created["note"]["meta"]["path"].as_str().unwrap().to_string();

    // 3. Switch to readonly mode and verify MCP `get` surfaces attachments + `get_asset` still works!
    notes
        .engine
        .command("notes.settings.set", json!({ "writePolicy": "readonly" }))
        .await
        .unwrap();

    let mcp_get = crate::mcp::handle_client_mcp(
        &notes.engine,
        "remote-host",
        json!({
            "sessionId": "s-ro",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": { "action": "get", "args": { "vaultId": "default", "path": note_path } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(mcp_get["isError"], false);
    let get_payload: Value = serde_json::from_str(mcp_get["content"][0]["text"].as_str().unwrap()).unwrap();
    let atts = get_payload["attachments"].as_array().unwrap();
    assert_eq!(atts.len(), 1);
    assert_eq!(atts[0], format!("../../{rel_img}"));
    assert!(get_payload["attachmentsHint"].as_str().unwrap().contains("get_asset"));

    let mcp_img = crate::mcp::handle_client_mcp(
        &notes.engine,
        "remote-host",
        json!({
            "sessionId": "s-ro",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "get_asset",
                "args": { "vaultId": "default", "notePath": note_path, "relPath": format!("../../{rel_img}") }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(mcp_img["isError"], false);
    let blocks = mcp_img["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["mimeType"], "image/png");
    assert_eq!(blocks[1]["data"], b64);

    // 4. Reject path escape and non-image reads via MCP get_asset
    let esc = crate::mcp::handle_client_mcp(
        &notes.engine,
        "remote-host",
        json!({
            "sessionId": "s-ro",
            "tool": "notes_call",
            "arguments": { "action": "get_asset", "args": { "relPath": "../../../etc/passwd" } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(esc["isError"], true);

    let non_img = crate::mcp::handle_client_mcp(
        &notes.engine,
        "remote-host",
        json!({
            "sessionId": "s-ro",
            "tool": "notes_call",
            "arguments": { "action": "get_asset", "args": { "relPath": "Welcome.md" } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(non_img["isError"], true);
}

fn sample_board_scene(title: &str, dark: bool) -> Value {
    json!({
        "type": "excalidraw",
        "version": 2,
        "source": "yi-console-test",
        "elements": [
            {
                "id": "n-start",
                "type": "rectangle",
                "x": 100.0,
                "y": 80.0,
                "width": 160.0,
                "height": 56.0,
                "strokeColor": "#3b82f6",
                "backgroundColor": "#eff6ff",
                "boundElements": [
                    { "id": "t-start", "type": "text" },
                    { "id": "a-1", "type": "arrow" }
                ]
            },
            {
                "id": "t-start",
                "type": "text",
                "containerId": "n-start",
                "x": 120.0,
                "y": 98.0,
                "width": 120.0,
                "height": 20.0,
                "text": title,
                "originalText": title
            },
            {
                "id": "n-end",
                "type": "ellipse",
                "x": 380.0,
                "y": 80.0,
                "width": 140.0,
                "height": 56.0,
                "strokeColor": "#10b981",
                "backgroundColor": "#ecfdf5",
                "boundElements": [
                    { "id": "t-end", "type": "text" },
                    { "id": "a-1", "type": "arrow" }
                ]
            },
            {
                "id": "t-end",
                "type": "text",
                "containerId": "n-end",
                "x": 410.0,
                "y": 98.0,
                "width": 80.0,
                "height": 20.0,
                "text": "Done",
                "originalText": "Done"
            },
            {
                "id": "a-1",
                "type": "arrow",
                "x": 260.0,
                "y": 108.0,
                "width": 120.0,
                "height": 1.0,
                "points": [[0.0, 0.0], [120.0, 0.0]],
                "startBinding": { "elementId": "n-start" },
                "endBinding": { "elementId": "n-end" },
                "strokeStyle": "solid",
                "boundElements": [{ "id": "t-a1", "type": "text" }]
            },
            {
                "id": "t-a1",
                "type": "text",
                "containerId": "a-1",
                "x": 300.0,
                "y": 96.0,
                "width": 40.0,
                "height": 18.0,
                "text": "ok",
                "originalText": "ok"
            },
            {
                "id": "t-free",
                "type": "text",
                "x": 100.0,
                "y": 20.0,
                "width": 180.0,
                "height": 22.0,
                "text": "SSO Flow Architecture",
                "originalText": "SSO Flow Architecture"
            },
            {
                "id": "n-deleted",
                "type": "rectangle",
                "x": 0.0,
                "y": 0.0,
                "width": 50.0,
                "height": 50.0,
                "isDeleted": true
            }
        ],
        "appState": {
            "theme": if dark { "dark" } else { "light" },
            "viewBackgroundColor": if dark { "#121212" } else { "#ffffff" }
        },
        "files": {}
    })
}

#[test]
fn board_png_codec_roundtrip_and_summary() {
    let scene = sample_board_scene("SSO Login Gate", false);
    // 1. Compressed v2 bstring PNG
    let png_v2 = crate::board::encode_test_excalidraw_png(&scene, true);
    let dec_v2 = crate::board::decode_excalidraw_png(&png_v2).unwrap();
    let sum = crate::board::summarize_board_scene(&dec_v2);
    assert_eq!(sum["theme"], "light");
    assert_eq!(sum["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(sum["nodes"][0]["id"], "n-start");
    assert_eq!(sum["nodes"][0]["label"], "SSO Login Gate");
    assert_eq!(sum["arrows"].as_array().unwrap().len(), 1);
    assert_eq!(sum["arrows"][0]["from"], "n-start");
    assert_eq!(sum["arrows"][0]["to"], "n-end");
    assert_eq!(sum["arrows"][0]["label"], "ok");
    assert_eq!(sum["texts"].as_array().unwrap().len(), 1);
    assert_eq!(sum["texts"][0]["text"], "SSO Flow Architecture");
    assert_eq!(sum["bounds"]["minX"], 100.0);
    assert_eq!(sum["bounds"]["maxX"], 520.0);

    // 2. Legacy uncompressed JSON PNG
    let png_v1 = crate::board::encode_test_excalidraw_png(&scene, false);
    let dec_v1 = crate::board::decode_excalidraw_png(&png_v1).unwrap();
    assert_eq!(
        crate::board::summarize_board_scene(&dec_v1)["nodes"].as_array().unwrap().len(),
        2
    );

    // 3. Invalid / non-Excalidraw PNGs rejected cleanly
    assert!(crate::board::decode_excalidraw_png(b"not-a-png").is_err());
    let plain_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0, 0, 0, 0];
    assert!(crate::board::decode_excalidraw_png(&plain_png).is_err());
}

#[tokio::test]
async fn mcp_board_read_patch_create_lock_undo_and_confirm() {
    use base64::Engine as _;
    use std::sync::Mutex as StdMutex;

    let tmp = TempDir::new().unwrap();
    let engine_slot: Arc<StdMutex<Option<Arc<crate::engine::Engine>>>> = Arc::new(StdMutex::new(None));
    let slot_cb = engine_slot.clone();

    // Mock desktop UI offscreen boardBridge reacting to `notes.boardRender` hub events
    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(move |ev: Value| {
            if ev.get("type").and_then(Value::as_str) != Some("notes.boardRender") {
                return;
            }
            let Some(req_id) = ev.get("reqId").and_then(Value::as_str).map(str::to_string) else {
                return;
            };
            let mode = ev["payload"]["mode"].as_str().unwrap_or("patch").to_string();
            let title = if mode == "create" {
                "Created By AI".to_string()
            } else {
                ev["payload"]["ops"][0]["text"]
                    .as_str()
                    .unwrap_or("Patched By AI")
                    .to_string()
            };
            let eng = slot_cb.lock().unwrap().clone();
            if let Some(eng) = eng {
                tokio::spawn(async move {
                    let png = crate::board::encode_test_excalidraw_png(&sample_board_scene(&title, false), true);
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                    let _ = eng
                        .command(
                            "notes.boardRenderResult",
                            json!({ "reqId": req_id, "ok": true, "dataBase64": b64 }),
                        )
                        .await;
                });
            }
        }),
    );
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();
    *engine_slot.lock().unwrap() = Some(notes.engine.clone());

    // Register bridge ready
    notes
        .engine
        .command("notes.boardBridgeReady", json!({ "clientKey": "test-ui", "ready": true }))
        .await
        .unwrap();

    // Upload initial `.excalidraw.png` and create host note embedding it
    let init_png = crate::board::encode_test_excalidraw_png(&sample_board_scene("Original Gate", false), true);
    let init_b64 = base64::engine::general_purpose::STANDARD.encode(&init_png);
    let up = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({ "vaultId": "default", "filename": "flow.excalidraw.png", "dataBase64": init_b64 }),
        )
        .await
        .unwrap();
    let board_rel = up["relPath"].as_str().unwrap().to_string();

    let created = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "title": "Board Spec",
                "body": format!("# Board Spec\n\n![Flow]({board_rel})\n"),
            }),
        )
        .await
        .unwrap();
    let note_path = created["note"]["meta"]["path"].as_str().unwrap().to_string();

    // 1. Readonly mode: `get_board` works and returns compact topology, while `patch_board` is blocked
    notes
        .engine
        .command("notes.settings.set", json!({ "writePolicy": "readonly" }))
        .await
        .unwrap();
    let gb = crate::mcp::handle_client_mcp(
        &notes.engine,
        "remote-host",
        json!({
            "sessionId": "s-ro",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": { "action": "get_board", "args": { "notePath": note_path, "relPath": board_rel } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(gb["isError"], false);
    let gb_json: Value = serde_json::from_str(gb["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(gb_json["nodes"][0]["label"], "Original Gate");

    let blocked = crate::mcp::handle_client_mcp(
        &notes.engine,
        "remote-host",
        json!({
            "sessionId": "s-ro",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_board",
                "args": { "relPath": board_rel, "ops": [{ "op": "update_label", "id": "n-start", "text": "Nope" }] }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(blocked["isError"], true);

    // 2. Direct mode: secret check rejects token; edit lock rejects concurrent patch; direct patch + binary Undo restores exact bytes
    notes
        .engine
        .command("notes.settings.set", json!({ "writePolicy": "direct" }))
        .await
        .unwrap();
    let secret_patch = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-1",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_board",
                "args": {
                    "relPath": board_rel,
                    "ops": [{ "op": "update_label", "id": "n-start", "text": "ghp_1234567890abcdefghijklmno" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(secret_patch["isError"], true);

    // Acquire editor lock -> patch_board rejected
    notes
        .engine
        .command(
            "notes.boardLock",
            json!({ "vaultId": "default", "relPath": board_rel, "lockId": "m-1", "locked": true }),
        )
        .await
        .unwrap();
    let locked_patch = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-1",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_board",
                "args": { "relPath": board_rel, "ops": [{ "op": "update_label", "id": "n-start", "text": "Blocked" }] }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(locked_patch["isError"], true);
    assert!(locked_patch["content"][0]["text"].as_str().unwrap().contains("open in the Excalidraw editor"));

    // Release lock -> direct patch succeeds
    notes
        .engine
        .command(
            "notes.boardLock",
            json!({ "vaultId": "default", "relPath": board_rel, "lockId": "m-1", "locked": false }),
        )
        .await
        .unwrap();
    let direct_patch = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-1",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_board",
                "args": {
                    "notePath": note_path,
                    "relPath": board_rel,
                    "ops": [{ "op": "update_label", "id": "n-start", "text": "Direct Updated Gate" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(direct_patch["isError"], false, "direct patch failed: {direct_patch}");
    let dp_json: Value = serde_json::from_str(direct_patch["content"][0]["text"].as_str().unwrap()).unwrap();
    let patch_undo_id = dp_json["undoId"].as_str().unwrap().to_string();

    let boot = notes.engine.command("notes.bootstrap", json!({})).await.unwrap();
    let root = std::path::PathBuf::from(boot["vaults"][0]["rootPath"].as_str().unwrap());
    let after_bytes = std::fs::read(root.join(&board_rel)).unwrap();
    assert_ne!(after_bytes, init_png);
    let after_sum = crate::board::summarize_board_scene(&crate::board::decode_excalidraw_png(&after_bytes).unwrap());
    assert_eq!(after_sum["nodes"][0]["label"], "Direct Updated Gate");

    // Binary Undo restores exact original `.excalidraw.png` bytes
    notes
        .engine
        .command("notes.undo", json!({ "undoId": patch_undo_id }))
        .await
        .unwrap();
    assert_eq!(std::fs::read(root.join(&board_rel)).unwrap(), init_png);

    // 3. Confirm mode: patch_board stages pending; Reject leaves disk untouched; create_board stages + Accept writes + Undo reverts both PNG and note
    notes
        .engine
        .command("notes.settings.set", json!({ "writePolicy": "confirm" }))
        .await
        .unwrap();
    let confirm_patch = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-2",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_board",
                "args": {
                    "notePath": note_path,
                    "relPath": board_rel,
                    "ops": [{ "op": "update_label", "id": "n-start", "text": "Staged Gate" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(confirm_patch["isError"], false);
    let cp_json: Value = serde_json::from_str(confirm_patch["content"][0]["text"].as_str().unwrap()).unwrap();
    let patch_pid = cp_json["pendingId"].as_str().unwrap().to_string();
    assert_eq!(std::fs::read(root.join(&board_rel)).unwrap(), init_png, "confirm mode must not touch disk");

    // Reject staged patch
    notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": patch_pid, "approve": false }))
        .await
        .unwrap();
    assert_eq!(std::fs::read(root.join(&board_rel)).unwrap(), init_png);

    // Confirm create_board with notePath + heading -> Accept -> Undo cleans up both PNG and Markdown
    let confirm_create = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-2",
            "tool": "notes_call",
            "arguments": {
                "action": "create_board",
                "args": {
                    "notePath": note_path,
                    "heading": "Generated Diagram",
                    "alt": "Auth Flow",
                    "mermaid": "flowchart TD\nA[Client] --> B[API]"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(confirm_create["isError"], false, "confirm create failed: {confirm_create}");
    let cc_json: Value = serde_json::from_str(confirm_create["content"][0]["text"].as_str().unwrap()).unwrap();
    let create_pid = cc_json["pendingId"].as_str().unwrap().to_string();
    let new_board_rel = cc_json["relPath"].as_str().unwrap().to_string();
    assert!(!root.join(&new_board_rel).exists(), "confirm create_board must not leave orphan PNG");

    let resolved = notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": create_pid, "approve": true }))
        .await
        .unwrap();
    let create_undo_id = resolved["result"]["undoId"].as_str().unwrap().to_string();
    assert!(root.join(&new_board_rel).exists());
    let note_after = std::fs::read_to_string(root.join(&note_path)).unwrap();
    assert!(note_after.contains("## Generated Diagram"));
    assert!(note_after.contains(&new_board_rel));

    // Undo board_create removes the new PNG and restores note Markdown
    notes
        .engine
        .command("notes.undo", json!({ "undoId": create_undo_id }))
        .await
        .unwrap();
    assert!(!root.join(&new_board_rel).exists(), "undo board_create should remove created PNG");
    let note_reverted = std::fs::read_to_string(root.join(&note_path)).unwrap();
    assert!(!note_reverted.contains(&new_board_rel));
}

#[tokio::test]
async fn board_review_fixes_leases_confirm_merge_undo_and_size_limit() {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let engine_slot: Arc<StdMutex<Option<Arc<crate::engine::Engine>>>> = Arc::new(StdMutex::new(None));
    let return_oversized = Arc::new(AtomicBool::new(false));
    let slot_cb = engine_slot.clone();
    let oversize_cb = return_oversized.clone();

    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(move |ev: Value| {
            if ev.get("type").and_then(Value::as_str) != Some("notes.boardRender") {
                return;
            }
            let Some(req_id) = ev.get("reqId").and_then(Value::as_str).map(str::to_string) else {
                return;
            };
            let eng = slot_cb.lock().unwrap().clone();
            let too_big = oversize_cb.load(Ordering::SeqCst);
            if let Some(eng) = eng {
                tokio::spawn(async move {
                    let png = if too_big {
                        vec![0x89u8; crate::vault::MAX_ASSET_BYTES + 64]
                    } else {
                        crate::board::encode_test_excalidraw_png(&sample_board_scene("Merged Board", false), true)
                    };
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                    let _ = eng
                        .command(
                            "notes.boardRenderResult",
                            json!({ "reqId": req_id, "ok": true, "dataBase64": b64 }),
                        )
                        .await;
                });
            }
        }),
    );
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();
    *engine_slot.lock().unwrap() = Some(notes.engine.clone());

    let boot = notes.engine.command("notes.bootstrap", json!({})).await.unwrap();
    let root = std::path::PathBuf::from(boot["vaults"][0]["rootPath"].as_str().unwrap());

    // 1. ri-0: Lock TTL expiration, bridge TTL expiration, and lockId unlock after file deletion
    let init_png = crate::board::encode_test_excalidraw_png(&sample_board_scene("Lock Test", false), true);
    let up = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({
                "vaultId": "default",
                "filename": "ephemeral.excalidraw.png",
                "dataBase64": base64::engine::general_purpose::STANDARD.encode(&init_png),
            }),
        )
        .await
        .unwrap();
    let eph_rel = up["relPath"].as_str().unwrap().to_string();

    notes.engine.set_board_lock_with_ttl("default", &eph_rel, "ttl-lock", Duration::from_millis(25));
    assert!(notes.engine.is_board_locked("default", &eph_rel));
    tokio::time::sleep(Duration::from_millis(45)).await;
    assert!(!notes.engine.is_board_locked("default", &eph_rel), "expired lock should auto-clear");

    notes.engine.set_board_bridge_with_ttl("ttl-bridge", Duration::from_millis(25));
    assert!(notes.engine.has_live_board_bridge());
    tokio::time::sleep(Duration::from_millis(45)).await;
    assert!(!notes.engine.has_live_board_bridge(), "expired bridge lease should auto-clear");

    // Acquire lock by basename, then delete file on disk, then unlock by lockId only
    let eph_base = eph_rel.rsplit('/').next().unwrap();
    notes
        .engine
        .command(
            "notes.boardLock",
            json!({ "vaultId": "default", "relPath": eph_base, "lockId": "del-lock", "locked": true }),
        )
        .await
        .unwrap();
    assert!(notes.engine.is_board_locked("default", &eph_rel));
    std::fs::remove_file(root.join(&eph_rel)).unwrap();
    notes
        .engine
        .command("notes.boardLock", json!({ "lockId": "del-lock", "locked": false }))
        .await
        .unwrap();
    assert!(
        !notes.engine.is_board_locked("default", &eph_rel),
        "unlocking by lockId must succeed even after board file is deleted"
    );

    // Register live bridge for remaining tests
    notes
        .engine
        .command("notes.boardBridgeReady", json!({ "clientKey": "live-ui", "ready": true }))
        .await
        .unwrap();

    // 2. ri-5: Oversized PNG (> 15 MiB) rejected before writing to disk
    notes.engine.command("notes.settings.set", json!({ "writePolicy": "direct" })).await.unwrap();
    return_oversized.store(true, Ordering::SeqCst);
    let oversized_res = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-sz",
            "tool": "notes_call",
            "arguments": { "action": "create_board", "args": { "mermaid": "flowchart TD\nA-->B" } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(oversized_res["isError"], true);
    assert!(oversized_res["content"][0]["text"].as_str().unwrap().contains("15 MiB"));
    return_oversized.store(false, Ordering::SeqCst);

    // 3. ri-1: Confirm mode stacks patch_text -> create_board -> patch_text into ONE pending write
    notes.engine.command("notes.settings.set", json!({ "writePolicy": "confirm" })).await.unwrap();
    let created = notes
        .engine
        .command("notes.create", json!({ "title": "Merge Spec", "body": "Line one\nLine two\n" }))
        .await
        .unwrap();
    let note_path = created["note"]["meta"]["path"].as_str().unwrap().to_string();

    let p1 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-merge",
            "tool": "notes_call",
            "arguments": { "action": "patch_text", "args": { "path": note_path, "oldText": "Line one", "newText": "Line ONE" } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(p1["isError"], false);

    let p2 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-merge",
            "tool": "notes_call",
            "arguments": {
                "action": "create_board",
                "args": { "notePath": note_path, "heading": "Diagram", "alt": "Flow", "mermaid": "flowchart TD\nA-->B" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(p2["isError"], false, "create_board merge failed: {p2}");
    let p2_json: Value = serde_json::from_str(p2["content"][0]["text"].as_str().unwrap()).unwrap();
    let merged_board_rel = p2_json["relPath"].as_str().unwrap().to_string();

    // Follow-up patch_text stacks onto the same `create_board` pending record without dropping its asset
    let p3 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-merge",
            "tool": "notes_call",
            "arguments": { "action": "patch_text", "args": { "path": note_path, "oldText": "Line two", "newText": "Line TWO" } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(p3["isError"], false);

    // Second concurrent create_board on the same note is cleanly rejected while first is still pending
    let p_dup_board = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-merge",
            "tool": "notes_call",
            "arguments": {
                "action": "create_board",
                "args": { "notePath": note_path, "mermaid": "flowchart TD\nC-->D" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(p_dup_board["isError"], true);

    let pending_list = notes.engine.command("notes.pending.list", json!({ "path": note_path })).await.unwrap();
    let arr = pending_list["pending"].as_array().unwrap();
    assert_eq!(arr.len(), 1, "expected exactly ONE unified pending write, got: {arr:?}");
    assert_eq!(arr[0]["op"], "create_board");
    assert_eq!(arr[0]["assetRelPath"], merged_board_rel);
    assert!(arr[0]["proposedAssetBase64"].as_str().is_some());
    let staged_raw = arr[0]["proposedRaw"].as_str().unwrap();
    assert!(staged_raw.contains("Line ONE") && staged_raw.contains("Line TWO") && staged_raw.contains(&merged_board_rel));

    let pid = arr[0]["pendingId"].as_str().unwrap().to_string();
    let resolved = notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid, "approve": true }))
        .await
        .unwrap();
    let undo_id = resolved["result"]["undoId"].as_str().unwrap().to_string();
    assert_eq!(
        notes.engine.command("notes.pending.list", json!({ "path": note_path })).await.unwrap()["pending"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(root.join(&merged_board_rel).exists());
    let final_note = std::fs::read_to_string(root.join(&note_path)).unwrap();
    assert!(final_note.contains("Line ONE") && final_note.contains("Line TWO") && final_note.contains(&merged_board_rel));

    // 4. ri-2: board_create undo checks lock AND modified board BEFORE touching host note
    notes
        .engine
        .command(
            "notes.boardLock",
            json!({ "vaultId": "default", "relPath": merged_board_rel, "lockId": "undo-lock", "locked": true }),
        )
        .await
        .unwrap();
    assert!(
        notes.engine.command("notes.undo", json!({ "undoId": undo_id })).await.is_err(),
        "board_create undo must fail while board is locked"
    );
    assert_eq!(
        std::fs::read_to_string(root.join(&note_path)).unwrap(),
        final_note,
        "locked undo must not mutate note"
    );
    assert!(root.join(&merged_board_rel).exists());

    // Unlock, then modify board on disk -> undo must fail with undoConflict without rolling back note!
    notes
        .engine
        .command("notes.boardLock", json!({ "lockId": "undo-lock", "locked": false }))
        .await
        .unwrap();
    let mod_png = crate::board::encode_test_excalidraw_png(&sample_board_scene("User Edited", false), true);
    std::fs::write(root.join(&merged_board_rel), &mod_png).unwrap();
    assert!(
        notes.engine.command("notes.undo", json!({ "undoId": undo_id })).await.is_err(),
        "board_create undo must reject when board was modified after creation"
    );
    assert_eq!(
        std::fs::read_to_string(root.join(&note_path)).unwrap(),
        final_note,
        "conflicting board_create undo must NOT roll back note markdown"
    );
    assert_eq!(std::fs::read(root.join(&merged_board_rel)).unwrap(), mod_png);
}

#[tokio::test]
async fn folder_rename_delete_duplicate_graph_and_unlinked_mentions() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(|_| {}),
    );
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // Create folder structure and interconnected notes
    notes
        .engine
        .command("notes.folder.create", json!({ "path": "Specs/Sub" }))
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "folder": "Specs/Sub",
                "title": "Alpha Spec",
                "body": "Core design doc.\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Overview",
                "body": "See [[Specs/Sub/Alpha Spec]] for details.\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Plain Ref",
                "body": "We discussed Alpha Spec during standup.\n```txt\nAlpha Spec in code\n```\n"
            }),
        )
        .await
        .unwrap();

    // Link a session to the nested note
    notes
        .engine
        .command(
            "notes.links.add",
            json!({
                "path": "Specs/Sub/Alpha Spec.md",
                "hostId": "local",
                "sessionId": "sess-1",
                "role": "implement"
            }),
        )
        .await
        .unwrap();

    // Unlinked mentions should pick up Plain Ref, but not Overview (already linked) or self
    let det = notes
        .engine
        .command("notes.get", json!({ "path": "Specs/Sub/Alpha Spec.md" }))
        .await
        .unwrap();
    let mentions = det["unlinkedMentions"].as_array().unwrap();
    assert_eq!(mentions.len(), 1);
    assert_eq!(mentions[0]["sourcePath"], "Plain Ref.md");

    // Reject moving folder into itself (exact case and cross-case)
    assert!(notes
        .engine
        .command(
            "notes.folder.rename",
            json!({ "fromPath": "Specs", "toPath": "Specs/Child" }),
        )
        .await
        .is_err());
    assert!(notes
        .engine
        .command(
            "notes.folder.rename",
            json!({ "fromPath": "Specs", "toPath": "specs/Child" }),
        )
        .await
        .is_err());

    // Case-only rename succeeds cleanly without stranding files
    let case_ren = notes
        .engine
        .command(
            "notes.folder.rename",
            json!({ "fromPath": "Specs", "toPath": "specs", "updateLinks": true }),
        )
        .await
        .unwrap();
    assert_eq!(case_ren["toFolder"], "specs");
    let case_back = notes
        .engine
        .command(
            "notes.folder.rename",
            json!({ "fromPath": "specs", "toPath": "Specs", "updateLinks": true }),
        )
        .await
        .unwrap();
    assert_eq!(case_back["toFolder"], "Specs");

    // Rename folder and verify links + wikilinks update
    let renamed = notes
        .engine
        .command(
            "notes.folder.rename",
            json!({ "fromPath": "Specs", "toPath": "Design", "updateLinks": true }),
        )
        .await
        .unwrap();
    assert_eq!(renamed["movedNotes"], 1);
    assert_eq!(renamed["updatedLinks"], 1);

    let ov = notes
        .engine
        .command("notes.get", json!({ "path": "Overview.md" }))
        .await
        .unwrap();
    assert!(ov["body"].as_str().unwrap().contains("[[Design/Sub/Alpha Spec]]"));

    let moved_det = notes
        .engine
        .command("notes.get", json!({ "path": "Design/Sub/Alpha Spec.md" }))
        .await
        .unwrap();
    assert_eq!(moved_det["meta"]["sessions"].as_array().unwrap().len(), 1);

    // Local 1-hop graph centered on Overview should include Overview and Alpha Spec
    let local_graph = notes
        .engine
        .command("notes.graph", json!({ "path": "Overview.md", "depth": 1 }))
        .await
        .unwrap();
    assert_eq!(local_graph["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(local_graph["edges"].as_array().unwrap().len(), 1);

    // Duplicate note creates a copy in the same folder
    let dup = notes
        .engine
        .command("notes.duplicate", json!({ "path": "Design/Sub/Alpha Spec.md" }))
        .await
        .unwrap();
    assert_eq!(dup["note"]["meta"]["path"], "Design/Sub/Alpha Spec Copy.md");

    // Soft-delete folder moves its notes into Trash
    let del = notes
        .engine
        .command("notes.folder.delete", json!({ "path": "Design", "permanent": false }))
        .await
        .unwrap();
    assert_eq!(del["deleted"], true);
    assert_eq!(del["movedToTrash"], true);
    assert_eq!(del["affectedNotes"], 2);

    let trash_list = notes
        .engine
        .command("notes.list", json!({ "trash": true }))
        .await
        .unwrap();
    assert!(trash_list["notes"].as_array().unwrap().len() >= 2);
}

#[tokio::test]
async fn empty_trash_purges_current_vault_protects_active_metadata_and_skips_escaping_symlinks() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(|_| {}),
    );
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();
    let default_root = data_dir.join("notes");

    // 1. Empty trash is idempotent when `.trash/` does not exist yet
    let initial = notes
        .engine
        .command("notes.trash.empty", json!({}))
        .await
        .unwrap();
    assert_eq!(initial["emptied"], true);
    assert_eq!(initial["deletedNotes"], 0);
    assert_eq!(initial["deletedFiles"], 0);

    // 2. Mount a second vault with its own trashed note to verify vault isolation
    let other_root = tmp.path().join("other-vault");
    std::fs::create_dir_all(&other_root).unwrap();
    let other_vault = notes
        .engine
        .command(
            "notes.vaults.add",
            json!({ "rootPath": other_root.to_string_lossy(), "name": "Other" }),
        )
        .await
        .unwrap();
    let other_vid = other_vault["id"].as_str().unwrap().to_string();
    notes
        .engine
        .command("notes.create", json!({ "vaultId": other_vid, "title": "OtherTrashed", "body": "keep in other vault\n" }))
        .await
        .unwrap();
    notes
        .engine
        .command("notes.delete", json!({ "vaultId": other_vid, "path": "OtherTrashed.md" }))
        .await
        .unwrap();
    // Switch active vault back to default (`notes.vaults.add` activates the newly added vault)
    notes
        .engine
        .command("notes.settings.set", json!({ "activeVaultId": "default" }))
        .await
        .unwrap();

    // 3. Populate default vault: active note, deleted note, reborn note, and soft-deleted folder with non-.md file + empty dir
    notes
        .engine
        .command("notes.create", json!({ "title": "Keep", "body": "stay alive\n" }))
        .await
        .unwrap();
    notes
        .engine
        .command("notes.links.add", json!({ "path": "Keep.md", "hostId": "local", "sessionId": "s-keep" }))
        .await
        .unwrap();

    notes
        .engine
        .command("notes.create", json!({ "title": "Gone", "body": "bye v1\n" }))
        .await
        .unwrap();
    notes
        .engine
        .command("notes.links.add", json!({ "path": "Gone.md", "hostId": "local", "sessionId": "s-gone" }))
        .await
        .unwrap();
    let gone_del = notes
        .engine
        .command("notes.delete", json!({ "path": "Gone.md" }))
        .await
        .unwrap();
    let gone_undo_id = gone_del["undoId"].as_str().unwrap().to_string();

    // Create `Reborn.md`, soft-delete it, then create a brand-new active `Reborn.md` with its own link & edit history
    notes
        .engine
        .command("notes.create", json!({ "title": "Reborn", "body": "old version\n" }))
        .await
        .unwrap();
    let reborn_del = notes
        .engine
        .command("notes.delete", json!({ "path": "Reborn.md" }))
        .await
        .unwrap();
    let reborn_old_undo_id = reborn_del["undoId"].as_str().unwrap().to_string();
    notes
        .engine
        .command("notes.create", json!({ "title": "Reborn", "body": "brand new version\n" }))
        .await
        .unwrap();
    notes
        .engine
        .cmd_save(&json!({ "path": "Reborn.md", "raw": "brand new version v2\n" }), "ai:local:s-reborn")
        .unwrap();
    notes
        .engine
        .command("notes.links.add", json!({ "path": "Reborn.md", "hostId": "local", "sessionId": "s-reborn" }))
        .await
        .unwrap();

    // Soft-delete a folder containing a nested note, a non-.md file, and an empty subfolder
    notes
        .engine
        .command("notes.folder.create", json!({ "path": "Archived/Sub" }))
        .await
        .unwrap();
    notes
        .engine
        .command("notes.folder.create", json!({ "path": "Archived/EmptySub" }))
        .await
        .unwrap();
    notes
        .engine
        .command("notes.create", json!({ "folder": "Archived/Sub", "title": "Nested", "body": "nested\n" }))
        .await
        .unwrap();
    std::fs::write(default_root.join("Archived/Sub/diagram.png"), b"fakepng").unwrap();
    notes
        .engine
        .command("notes.folder.delete", json!({ "path": "Archived", "permanent": false }))
        .await
        .unwrap();

    // Verify 3 notes are in default vault's trash
    let before = notes
        .engine
        .command("notes.list", json!({ "trash": true }))
        .await
        .unwrap();
    assert_eq!(before["counts"]["trash"], 3);

    // On Unix, plant escaping file & dir symlinks inside `.trash/` and verify they are skipped safely
    #[cfg(unix)]
    let outside_dir = {
        use std::os::unix::fs::symlink;
        let out = tmp.path().join("outside-target");
        std::fs::create_dir_all(&out).unwrap();
        let out_file = out.join("secret.txt");
        std::fs::write(&out_file, "do-not-delete").unwrap();
        symlink(&out_file, default_root.join(".trash/escape.txt")).unwrap();
        symlink(&out, default_root.join(".trash/escape-dir")).unwrap();
        out
    };

    // 4. Execute `notes.trash.empty` on default vault
    let emptied = notes
        .engine
        .command("notes.trash.empty", json!({}))
        .await
        .unwrap();
    assert_eq!(emptied["emptied"], true);
    assert_eq!(emptied["deletedNotes"], 3);
    assert!(emptied["deletedFiles"].as_u64().unwrap() >= 4);

    #[cfg(unix)]
    {
        assert_eq!(emptied["skippedSymlinks"], 2);
        assert!(outside_dir.join("secret.txt").is_file(), "external symlink target must never be deleted");
        assert!(default_root.join(".trash/escape.txt").symlink_metadata().is_ok());
        assert!(default_root.join(".trash/escape-dir").symlink_metadata().is_ok());
        assert!(!default_root.join(".trash/Gone.md").exists());
        assert!(!default_root.join(".trash/Archived").exists());
    }
    #[cfg(not(unix))]
    {
        assert_eq!(emptied["skippedSymlinks"], 0);
        assert!(!default_root.join(".trash").exists(), "empty .trash directory should be removed");
    }

    // 5. Verify index & metadata state
    let after = notes
        .engine
        .command("notes.list", json!({ "trash": true }))
        .await
        .unwrap();
    assert_eq!(after["counts"]["trash"], 0);
    assert_eq!(after["notes"].as_array().unwrap().len(), 0);

    // Active note `Keep.md` and its link are untouched
    let keep_links = notes
        .engine
        .command("notes.links.list", json!({ "path": "Keep.md" }))
        .await
        .unwrap();
    assert_eq!(keep_links["links"].as_array().unwrap().len(), 1);

    // Purged `Gone.md` metadata and soft-delete undo entry are gone
    let gone_links = notes
        .engine
        .command("notes.links.list", json!({ "path": "Gone.md" }))
        .await
        .unwrap();
    assert_eq!(gone_links["links"].as_array().unwrap().len(), 0);
    assert!(
        notes.engine.command("notes.undo", json!({ "undoId": gone_undo_id })).await.is_err(),
        "undo must not resurrect a note after emptying trash"
    );

    // Reborn active note keeps its link & non-trash edit history, while stale trash undo entry is removed
    let reborn_links = notes
        .engine
        .command("notes.links.list", json!({ "path": "Reborn.md" }))
        .await
        .unwrap();
    assert_eq!(reborn_links["links"].as_array().unwrap().len(), 1);
    let reborn_hist = notes
        .engine
        .command("notes.history.list", json!({ "path": "Reborn.md" }))
        .await
        .unwrap();
    assert!(
        !reborn_hist["entries"].as_array().unwrap().is_empty(),
        "active Reborn.md version history must be preserved"
    );
    assert!(
        notes.engine.command("notes.undo", json!({ "undoId": reborn_old_undo_id })).await.is_err(),
        "stale soft-delete undo row pointing into .trash/ must be removed"
    );

    // Second vault's trash is untouched
    let other_trash = notes
        .engine
        .command("notes.list", json!({ "vaultId": other_vid, "trash": true }))
        .await
        .unwrap();
    assert_eq!(other_trash["counts"]["trash"], 1);

    // AI MCP must not expose any trash purge action
    let ai_attempt = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({ "sessionId": "s-keep", "tool": "notes_call", "arguments": { "action": "empty_trash", "args": {} } }),
    )
    .await
    .unwrap();
    assert_eq!(ai_attempt["isError"], true);

    // 6. On Unix, if `.trash` itself is a symlink escaping the vault, reject cleanly without touching target
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_vault_dir = tmp.path().join("sym-vault");
        let victim_dir = tmp.path().join("victim-dir");
        std::fs::create_dir_all(&sym_vault_dir).unwrap();
        std::fs::create_dir_all(&victim_dir).unwrap();
        std::fs::write(victim_dir.join("precious.md"), "must survive").unwrap();
        symlink(&victim_dir, sym_vault_dir.join(".trash")).unwrap();
        let sv = notes
            .engine
            .command(
                "notes.vaults.add",
                json!({ "rootPath": sym_vault_dir.to_string_lossy(), "name": "SymVault" }),
            )
            .await
            .unwrap();
        let sv_id = sv["id"].as_str().unwrap();
        let err = notes
            .engine
            .command("notes.trash.empty", json!({ "vaultId": sv_id }))
            .await;
        assert!(err.is_err(), "symlinked .trash folder must be rejected");
        assert!(victim_dir.join("precious.md").is_file(), "victim dir contents must survive");
    }
}

#[tokio::test]
async fn empty_trash_handles_case_variant_prefix_and_partial_purge_sync() {
    use std::collections::HashSet;

    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(|_| {}),
    );
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();

    // 1. Direct store verification: `.Trash/` case-variant prefix and partial purge preservation
    let store = crate::store::Store::open(&tmp.path().join("direct-notes.db")).unwrap();
    let now = crate::store::now_ms();
    for (id, rel_path, sid) in [
        ("l1", "Dir/Gone.md", "s1"),
        ("l2", ".Trash/Dir/Gone.md", "s2"),
        ("l3", "Dir/StillLocked.md", "s3"),
        ("l4", ".trash/Dir/StillLocked.md", "s4"),
        ("l5", "Dir/Reborn.md", "s5"),
    ] {
        store
            .upsert_link(&crate::types::NoteSessionLink {
                id: id.into(),
                vault_id: "default".into(),
                rel_path: rel_path.into(),
                host_id: "local".into(),
                session_id: sid.into(),
                role: "implement".into(),
                title_snapshot: "T".into(),
                tool_snapshot: "claude".into(),
                created_at: now,
            })
            .unwrap();
    }
    store
        .push_history(&crate::types::HistoryEntry {
            undo_id: "u-locked".into(),
            vault_id: "default".into(),
            kind: "delete".into(),
            rel_path: "Dir/StillLocked.md".into(),
            from_path: Some(".Trash/Dir/StillLocked.md".into()),
            before_raw: Some("locked".into()),
            after_raw: None,
            asset_rel_path: None,
            before_asset_base64: None,
            after_asset_base64: None,
            actor: "user".into(),
            created_at: now,
        })
        .unwrap();
    store
        .push_history(&crate::types::HistoryEntry {
            undo_id: "u-gone".into(),
            vault_id: "default".into(),
            kind: "delete".into(),
            rel_path: "Dir/Gone.md".into(),
            from_path: Some(".Trash/Dir/Gone.md".into()),
            before_raw: Some("gone".into()),
            after_raw: None,
            asset_rel_path: None,
            before_asset_base64: None,
            after_asset_base64: None,
            actor: "user".into(),
            created_at: now,
        })
        .unwrap();

    let active: HashSet<String> = HashSet::from(["Dir/Reborn.md".to_string()]);
    let remaining: HashSet<String> = HashSet::from([".trash/Dir/StillLocked.md".to_string()]);
    store
        .purge_trash_metadata(
            "default",
            &[".Trash/Dir/Gone.md".to_string(), ".Trash/Dir/Reborn.md".to_string()],
            &active,
            &remaining,
        )
        .unwrap();

    assert!(store.links_for_note("default", "Dir/Gone.md").unwrap().is_empty());
    assert!(store.links_for_note("default", ".Trash/Dir/Gone.md").unwrap().is_empty());
    assert!(store.get_history("u-gone").unwrap().is_none());
    assert_eq!(store.links_for_note("default", "Dir/StillLocked.md").unwrap().len(), 1);
    assert_eq!(store.links_for_note("default", ".trash/Dir/StillLocked.md").unwrap().len(), 1);
    assert!(store.get_history("u-locked").unwrap().is_some());
    assert_eq!(store.links_for_note("default", "Dir/Reborn.md").unwrap().len(), 1);

    // 2. End-to-end Windows test: mid-purge file lock error still syncs index & purges already-deleted
    //    folder-trashed note metadata while preserving the locked note's metadata until retry succeeds.
    #[cfg(windows)]
    {
        let root = data_dir.join("notes");
        notes
            .engine
            .command("notes.folder.create", json!({ "path": "Batch" }))
            .await
            .unwrap();
        notes
            .engine
            .command("notes.create", json!({ "folder": "Batch", "title": "aa_deletable", "body": "a\n" }))
            .await
            .unwrap();
        notes
            .engine
            .command("notes.create", json!({ "folder": "Batch", "title": "zz_locked", "body": "z\n" }))
            .await
            .unwrap();
        notes
            .engine
            .command("notes.links.add", json!({ "path": "Batch/aa_deletable.md", "hostId": "local", "sessionId": "s-a" }))
            .await
            .unwrap();
        notes
            .engine
            .command("notes.links.add", json!({ "path": "Batch/zz_locked.md", "hostId": "local", "sessionId": "s-z" }))
            .await
            .unwrap();
        notes
            .engine
            .command("notes.folder.delete", json!({ "path": "Batch", "permanent": false }))
            .await
            .unwrap();

        // Rename `.trash` -> `.Trash` to also exercise case-variant directory name on Windows
        let upper_trash = root.join(".Trash");
        std::fs::rename(root.join(".trash"), &upper_trash).unwrap();

        // Hold an open handle with FILE_SHARE_READ only (share_mode(1), no FILE_SHARE_DELETE) so
        // deletion fails mid-way while VaultIndex can still read and index the surviving locked file.
        use std::os::windows::fs::OpenOptionsExt;
        let locked_handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(upper_trash.join("Batch").join("zz_locked.md"))
            .unwrap();
        let partial_res = notes.engine.command("notes.trash.empty", json!({})).await;
        assert!(partial_res.is_err(), "locked file should cause empty trash to return Err");

        // Index and metadata for aa_deletable.md must already be synced even though empty returned Err
        let mid_trash = notes
            .engine
            .command("notes.list", json!({ "trash": true }))
            .await
            .unwrap();
        assert_eq!(mid_trash["counts"]["trash"], 1, "index should immediately drop already-deleted note");
        let a_links = notes
            .engine
            .command("notes.links.list", json!({ "path": ".trash/Batch/aa_deletable.md" }))
            .await
            .unwrap();
        assert_eq!(a_links["links"].as_array().unwrap().len(), 0, "deleted folder note metadata must not orphan");
        let a_orig_links = notes
            .engine
            .command("notes.links.list", json!({ "path": "Batch/aa_deletable.md" }))
            .await
            .unwrap();
        assert_eq!(a_orig_links["links"].as_array().unwrap().len(), 0, "original path must not retain trashed links");
        let z_links = notes
            .engine
            .command("notes.links.list", json!({ "path": ".trash/Batch/zz_locked.md" }))
            .await
            .unwrap();
        assert_eq!(z_links["links"].as_array().unwrap().len(), 1, "remaining locked note metadata must stay intact");

        // Release handle and retry -> completes cleanly and purges zz_locked.md metadata too
        drop(locked_handle);
        let retry_res = notes.engine.command("notes.trash.empty", json!({})).await.unwrap();
        assert_eq!(retry_res["deletedNotes"], 1);
        let final_z_links = notes
            .engine
            .command("notes.links.list", json!({ "path": ".trash/Batch/zz_locked.md" }))
            .await
            .unwrap();
        assert_eq!(final_z_links["links"].as_array().unwrap().len(), 0);
        assert!(!root.join(".trash").exists() && !upper_trash.exists());
    }
}

#[test]
fn round2_vault_path_hardening_blocks_drive_trailing_dots_shortnames_and_symlinks() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("vault");
    std::fs::create_dir_all(root.join(".obsidian")).unwrap();
    std::fs::write(root.join(".obsidian/secret.md"), "top secret").unwrap();
    let outside = tmp.path().join("outside.md");
    std::fs::write(&outside, "outside secret").unwrap();

    // Colon/drive in non-first segment, Windows trailing dots/spaces, and 8.3 short names must all be rejected
    assert!(resolve_in_vault(&root, "sub/Z:evil.md", false).is_err());
    assert!(resolve_in_vault(&root, ".. /a.md", false).is_err());
    assert!(resolve_in_vault(&root, ". /a.md", false).is_err());
    assert!(resolve_in_vault(&root, ".obsidian./a.md", false).is_err());
    assert!(resolve_in_vault(&root, ".obsidian /a.md", false).is_err());
    assert!(resolve_in_vault(&root, ".OBSID~1/a.md", false).is_err());
    assert!(resolve_in_vault(&root, ".TRASH~1/a.md", false).is_err());
    assert!(resolve_in_vault(&root, ".YI-NO~1/a.md", false).is_err());
    assert!(resolve_in_vault(&root, ".GIT~1/config", false).is_err());
    // Real Windows NTFS 8.3 short names strip the leading dot
    assert!(resolve_in_vault(&root, "OBSIDI~1/a.md", false).is_err());
    assert!(resolve_in_vault(&root, "TRASH~1/a.md", false).is_err());
    assert!(resolve_in_vault(&root, "YI-NOT~1/a.md", false).is_err());
    assert!(resolve_in_vault(&root, "GIT~1/config", false).is_err());

    #[cfg(unix)]
    {
        // In-vault symlink pointing to reserved `.obsidian` directory must be rejected
        std::os::unix::fs::symlink(root.join(".obsidian"), root.join("sneaky")).unwrap();
        assert!(resolve_in_vault(&root, "sneaky/secret.md", false).is_err());

        // Dangling symlink pointing outside the vault must also be rejected (prevents write-through creation)
        std::os::unix::fs::symlink(tmp.path().join("dangling-target.md"), root.join("dangling.md")).unwrap();
        assert!(resolve_in_vault(&root, "dangling.md", false).is_err());
    }
}

#[tokio::test]
async fn round2_trash_history_isolation_permanent_delete_and_hardlink_rename() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(
        tmp.path().join("client"),
        None,
        false,
        Arc::new(|_| {}),
    );
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // 1. Create a note, save an edit, then soft-delete it
    notes
        .engine
        .command("notes.create", json!({ "title": "Specs", "body": "Old trashed secret v1\n" }))
        .await
        .unwrap();
    let del_soft = notes
        .engine
        .command("notes.delete", json!({ "path": "Specs.md", "permanent": false }))
        .await
        .unwrap();
    let soft_undo = del_soft["undoId"].as_str().unwrap().to_string();
    assert!(!soft_undo.is_empty());

    // 2. Recreate a brand-new note with the exact same path
    notes
        .engine
        .command("notes.create", json!({ "title": "Specs", "body": "Fresh brand new note\n" }))
        .await
        .unwrap();
    let hist = notes
        .engine
        .command("notes.history.list", json!({ "path": "Specs.md" }))
        .await
        .unwrap();
    let items = hist["entries"].as_array().unwrap();
    for item in items {
        assert_ne!(item["kind"], "delete", "soft-delete snapshot leaked into live note history: {item}");
        let raw_preview = item["preview"].as_str().unwrap_or("");
        assert!(
            !raw_preview.contains("Old trashed secret"),
            "old trashed content leaked into new same-name note history: {item}"
        );
    }

    // 2b. Permanently deleting a trashed note with NO live same-name conflict must purge its `from_path` undo tombstone
    notes
        .engine
        .command("notes.create", json!({ "title": "Ghost", "body": "Must stay dead\n" }))
        .await
        .unwrap();
    let del_ghost = notes
        .engine
        .command("notes.delete", json!({ "path": "Ghost.md", "permanent": false }))
        .await
        .unwrap();
    let ghost_undo = del_ghost["undoId"].as_str().unwrap().to_string();
    notes
        .engine
        .command("notes.delete", json!({ "path": ".trash/Ghost.md", "permanent": true }))
        .await
        .unwrap();
    let revive = notes.engine.command("notes.undo", json!({ "undoId": ghost_undo })).await;
    assert!(
        revive.is_err(),
        "permanently deleted trashed note must not be resurrectable via old undoId"
    );
    let err_msg = revive.unwrap_err().to_string();
    assert!(
        err_msg.to_ascii_lowercase().contains("not found") || err_msg.contains("undo"),
        "expected undo-not-found error (tombstone purged), got: {err_msg}"
    );
    assert!(
        notes.engine.command("notes.get", json!({ "path": "Ghost.md" })).await.is_err(),
        "Ghost.md must remain deleted on disk"
    );

    // 3. Permanent delete must NOT write deleted prose back into SQLite history
    notes
        .engine
        .command("notes.create", json!({ "title": "BurnMe", "body": "Ephemeral private note\n" }))
        .await
        .unwrap();
    let perm = notes
        .engine
        .command("notes.delete", json!({ "path": "BurnMe.md", "permanent": true }))
        .await
        .unwrap();
    assert_eq!(perm["deleted"], true);
    assert!(perm["undoId"].is_null());
    let perm_hist = notes
        .engine
        .command("notes.history.list", json!({ "path": "BurnMe.md" }))
        .await
        .unwrap();
    assert_eq!(perm_hist["entries"].as_array().unwrap().len(), 0);

    // 4. On Unix, renaming a note onto a distinct hardlinked destination (including case-only variant) must fail and roll back
    #[cfg(unix)]
    {
        let boot = notes.engine.command("notes.bootstrap", json!({})).await.unwrap();
        let vault_root = std::path::PathBuf::from(boot["vaults"][0]["rootPath"].as_str().unwrap());
        notes
            .engine
            .command("notes.create", json!({ "title": "SrcNote", "body": "Source\n" }))
            .await
            .unwrap();
        std::fs::hard_link(vault_root.join("SrcNote.md"), vault_root.join("HardDst.md")).unwrap();
        let res = notes
            .engine
            .command("notes.rename", json!({ "fromPath": "SrcNote.md", "toPath": "HardDst.md" }))
            .await;
        assert!(res.is_err(), "rename onto existing hardlink at distinct path must be rejected");
        assert!(vault_root.join("SrcNote.md").is_file());
        assert!(vault_root.join("HardDst.md").is_file());

        // Case-only hardlink variant on case-sensitive Unix filesystems must also be rejected and rolled back cleanly
        if std::fs::hard_link(vault_root.join("SrcNote.md"), vault_root.join("srcnote.md")).is_ok() {
            let res_case = notes
                .engine
                .command("notes.rename", json!({ "fromPath": "SrcNote.md", "toPath": "srcnote.md" }))
                .await;
            assert!(res_case.is_err(), "case-only rename onto distinct hardlink must be rejected");
            assert!(vault_root.join("SrcNote.md").is_file(), "SrcNote.md must be restored after rollback");
            assert!(vault_root.join("srcnote.md").is_file(), "srcnote.md must remain untouched");
        }
    }
}

#[test]
fn round3_detect_secret_and_blockquote_checkbox() {
    // Cross-line heading followed by normal prose must NOT trigger secret detection
    assert!(crate::markdown::detect_secret("### Password:\nRequirements and design overview.\n").is_none());
    // Valid shell environment variable placeholders remain allowed
    assert!(crate::markdown::detect_secret("password = $DB_PASSWORD\n").is_none());
    assert!(crate::markdown::detect_secret("api_key = ${API_SECRET_KEY}\n").is_none());
    // Real secrets starting with `$` (passwords, bcrypt hashes) MUST still be caught
    assert!(crate::markdown::detect_secret("password = \"$uperSecretPass123!\"\n").is_some());
    assert!(crate::markdown::detect_secret("password = \"$2b$12$abcdefghij1234567890\"\n").is_some());

    // Blockquoted checkboxes (`> - [ ]`) toggle cleanly on the backend to match Read Mode UI
    let toggled = crate::markdown::toggle_check_at_line("> - [ ] Quoted task\n", 1, true).unwrap();
    assert_eq!(toggled, "> - [x] Quoted task\n");
    let untoggled = crate::markdown::toggle_check_at_line(">> - [x] Deep quoted\n", 1, false).unwrap();
    assert_eq!(untoggled, ">> - [ ] Deep quoted\n");
}
