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

    // 4. Moving across folders with same basename does NOT rewrite `[[Spec]]`; multi-backticks & aliases untouched while quoted YAML wikilink rewrites
    let same_base = "---\nref: \"[[Spec]]\"\naliases:\n  - \"[[Spec]]\"\n---\nSee [[Spec]] and ``[[A/Spec]]``.\n";
    assert!(rewrite_wikilinks(same_base, "A/Spec.md", "B/Spec.md").is_none());
    let renamed = rewrite_wikilinks(same_base, "A/Spec.md", "A/SpecV2.md").unwrap();
    assert!(renamed.contains("ref: \"[[SpecV2]]\""), "quoted frontmatter wikilink should rewrite:\n{renamed}");
    assert!(renamed.contains("- \"[[Spec]]\""), "aliases frontmatter should stay untouched:\n{renamed}");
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

fn make_valid_png(payload_len: usize) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D];
    bytes.resize(bytes.len() + payload_len, 0x42);
    bytes
}

#[tokio::test]
async fn notebook_indexing_detach_lazy_fetch_rehydration_export_and_history() {
    use base64::Engine as _;

    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();
    let root = data_dir.join("notes");

    // Seed a target Markdown note for wikilink resolution from inside a notebook
    notes
        .engine
        .command("notes.create", json!({ "title": "Target Doc", "body": "# Target Doc\n" }))
        .await
        .unwrap();

    // Build an .ipynb with >128 KiB image output, >128 KiB stdout stream, markdown H1/H2/wikilink, and metadata
    let big_png = make_valid_png(120 * 1024); // ~160 KiB base64 -> exceeds 128 KiB threshold
    let big_png_b64 = base64::engine::general_purpose::STANDARD.encode(&big_png);
    assert!(big_png_b64.len() > crate::notebook::INLINE_OUTPUT_THRESHOLD);
    let big_stdout = format!("metric_token_alpha=42\n{}", "x".repeat(140 * 1024));
    let secret_html_sentinel = "GIANT_HTML_BLOB_DO_NOT_INDEX_99999";
    let huge_html = format!("<div>{secret_html_sentinel}{}</div>", "a".repeat(150 * 1024));

    let nb_json = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {
            "kernelspec": { "display_name": "Python 3", "language": "python", "name": "python3" },
            "yi_console": {
                "project": "analytics",
                "artifact_type": "analysis",
                "tags": ["ml", "eda"]
            }
        },
        "cells": [
            {
                "id": "md-intro",
                "cell_type": "markdown",
                "metadata": {},
                "source": ["# Revenue Notebook\n", "\n", "References [[Target Doc]] and #metrics.\n", "## Section Two\n"]
            },
            {
                "id": "code-plot",
                "cell_type": "code",
                "metadata": {},
                "execution_count": 1,
                "source": ["import matplotlib.pyplot as plt\n", "print('unique_code_symbol_777')\n"],
                "outputs": [
                    {
                        "output_type": "stream",
                        "name": "stdout",
                        "text": big_stdout
                    },
                    {
                        "output_type": "display_data",
                        "metadata": {},
                        "data": {
                            "image/png": big_png_b64,
                            "text/html": huge_html,
                            "text/plain": "<Figure>"
                        }
                    }
                ]
            }
        ]
    });
    let nb_str = serde_json::to_string_pretty(&nb_json).unwrap();
    std::fs::write(root.join("Analysis.ipynb"), &nb_str).unwrap();

    // Also test nbformat v3 read-only indexing compat
    let v3_nb = json!({
        "nbformat": 3,
        "nbformat_minor": 0,
        "metadata": { "language_info": { "name": "python" } },
        "worksheets": [{
            "cells": [
                { "cell_type": "heading", "level": 1, "source": "Legacy V3 Title" },
                { "cell_type": "code", "input": "print('legacy_v3_needle')", "outputs": [] }
            ]
        }]
    });
    std::fs::write(root.join("LegacyV3.ipynb"), serde_json::to_string(&v3_nb).unwrap()).unwrap();

    // 1. Refresh & verify skinny indexing (title from H1, kernelLang, cellCount, outline, wikilinks, search excludes base64/HTML)
    let listed = notes
        .engine
        .command("notes.list", json!({ "refresh": true }))
        .await
        .unwrap();
    let nb_meta = listed["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"] == "Analysis.ipynb")
        .expect("Analysis.ipynb should be indexed");
    assert_eq!(nb_meta["docKind"], "notebook");
    assert_eq!(nb_meta["title"], "Revenue Notebook");
    assert_eq!(nb_meta["kernelLang"], "python");
    assert_eq!(nb_meta["cellCount"], 2);
    assert_eq!(nb_meta["project"], "analytics");
    assert_eq!(nb_meta["artifactType"], "analysis");

    let v3_meta = listed["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"] == "LegacyV3.ipynb")
        .expect("LegacyV3.ipynb should be indexed");
    assert_eq!(v3_meta["title"], "Legacy V3 Title");
    assert_eq!(v3_meta["cellCount"], 2);

    // Search finds code source and <=2KiB stdout prefix, plus v3 source, but NEVER base64 or HTML blobs
    let hit_code = notes
        .engine
        .command("notes.search", json!({ "query": "unique_code_symbol_777" }))
        .await
        .unwrap();
    assert_eq!(hit_code["hits"][0]["meta"]["path"], "Analysis.ipynb");
    let hit_stdout = notes
        .engine
        .command("notes.search", json!({ "query": "metric_token_alpha" }))
        .await
        .unwrap();
    assert_eq!(hit_stdout["hits"][0]["meta"]["path"], "Analysis.ipynb");
    let hit_v3 = notes
        .engine
        .command("notes.search", json!({ "query": "legacy_v3_needle" }))
        .await
        .unwrap();
    assert_eq!(hit_v3["hits"][0]["meta"]["path"], "LegacyV3.ipynb");
    let miss_html = notes
        .engine
        .command("notes.search", json!({ "query": secret_html_sentinel }))
        .await
        .unwrap();
    assert!(miss_html["hits"].as_array().unwrap().is_empty(), "HTML blob must never be indexed");
    let miss_b64 = notes
        .engine
        .command("notes.search", json!({ "query": &big_png_b64[20..60] }))
        .await
        .unwrap();
    assert!(miss_b64["hits"].as_array().unwrap().is_empty(), "base64 image must never be indexed");

    // 2. notes.get detaches >128 KiB outputs into __yiOutputRef placeholders; outline/outlinks populated
    let detail = notes
        .engine
        .command("notes.get", json!({ "path": "Analysis.ipynb" }))
        .await
        .unwrap();
    let etag = detail["meta"]["etag"].as_str().unwrap().to_string();
    assert_eq!(detail["outline"].as_array().unwrap().len(), 2);
    assert_eq!(detail["outline"][0]["line"], 1);
    assert_eq!(detail["outlinks"][0]["resolvedPath"], "Target Doc.md");
    assert_eq!(detail["body"], "", "notebook NoteDetail.body should be empty to avoid duplicating raw JSON");
    let skinny_raw = detail["raw"].as_str().unwrap();
    assert!(skinny_raw.len() < 10_000, "detached notebook payload should be skinny, got {} bytes", skinny_raw.len());
    let skinny_val: Value = serde_json::from_str(skinny_raw).unwrap();
    let stdout_ref = &skinny_val["cells"][1]["outputs"][0]["text"]["__yiOutputRef"];
    assert_eq!(stdout_ref["id"], "c1-o0-stream_stdout");
    assert_eq!(stdout_ref["mime"], "stream/stdout");
    let png_ref = &skinny_val["cells"][1]["outputs"][1]["data"]["image/png"]["__yiOutputRef"];
    let ref_id = png_ref["id"].as_str().unwrap().to_string();
    let ref_sha = png_ref["sha256"].as_str().unwrap().to_string();
    assert_eq!(ref_id, "c1-o1-image_png");
    assert_eq!(ref_sha.len(), 64);

    // includeFullRaw returns full un-detached raw JSON
    let full_detail = notes
        .engine
        .command("notes.get", json!({ "path": "Analysis.ipynb", "includeFullRaw": true }))
        .await
        .unwrap();
    assert!(!full_detail["raw"].as_str().unwrap().contains("__yiOutputRef"));

    // 3. Lazy output fetch: valid fetch succeeds; wrong etag or wrong sha256 returns CONFLICT
    let fetched = notes
        .engine
        .command(
            "notes.notebookOutput",
            json!({ "path": "Analysis.ipynb", "refId": ref_id, "expectedEtag": etag, "sha256": ref_sha }),
        )
        .await
        .unwrap();
    assert_eq!(fetched["refId"], ref_id);
    assert_eq!(fetched["mime"], "image/png");
    assert_eq!(fetched["value"], big_png_b64);

    // Also verify `expectedSha256` parameter alias on notes.notebookOutput
    let fetched_alias = notes
        .engine
        .command(
            "notes.notebookOutput",
            json!({ "path": "Analysis.ipynb", "refId": ref_id, "expectedEtag": etag, "expectedSha256": ref_sha }),
        )
        .await
        .unwrap();
    assert_eq!(fetched_alias["value"], big_png_b64);
    let bad_alias_sha = notes
        .engine
        .command(
            "notes.notebookOutput",
            json!({ "path": "Analysis.ipynb", "refId": ref_id, "expectedSha256": "0000000000000000000000000000000000000000000000000000000000000000" }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        bad_alias_sha.downcast_ref::<yi_proto::AppError>().map(|e| e.code),
        Some(yi_proto::error_codes::CONFLICT)
    );

    let bad_etag = notes
        .engine
        .command(
            "notes.notebookOutput",
            json!({ "path": "Analysis.ipynb", "refId": ref_id, "expectedEtag": "0:deadbeef" }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        bad_etag.downcast_ref::<yi_proto::AppError>().map(|e| e.code),
        Some(yi_proto::error_codes::CONFLICT)
    );
    let bad_sha = notes
        .engine
        .command(
            "notes.notebookOutput",
            json!({ "path": "Analysis.ipynb", "refId": ref_id, "sha256": "0000000000000000000000000000000000000000000000000000000000000000" }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        bad_sha.downcast_ref::<yi_proto::AppError>().map(|e| e.code),
        Some(yi_proto::error_codes::CONFLICT)
    );

    // 4. Original-disk lossless rehydration: reorder cells AND duplicate the cell with __yiOutputRef!
    let mut edited_nb = skinny_val.clone();
    {
        let cells = edited_nb["cells"].as_array_mut().unwrap();
        let code_cell_copy = cells[1].clone();
        cells.swap(0, 1); // move code cell to index 0 (old index was 1!)
        let mut dup_cell = code_cell_copy;
        dup_cell["id"] = json!("code-plot-copy");
        cells.push(dup_cell); // duplicate cell referencing the EXACT same ref_id!
    }
    let saved = notes
        .engine
        .command(
            "notes.save",
            json!({
                "path": "Analysis.ipynb",
                "expectedEtag": etag,
                "raw": serde_json::to_string(&edited_nb).unwrap(),
            }),
        )
        .await
        .unwrap();
    let new_etag = saved["note"]["meta"]["etag"].as_str().unwrap().to_string();
    assert_eq!(saved["note"]["meta"]["cellCount"], 3);

    // Verify disk file has ZERO __yiOutputRef placeholders and BOTH reordered & duplicated cells have exact original PNG
    let on_disk_str = std::fs::read_to_string(root.join("Analysis.ipynb")).unwrap();
    assert!(!on_disk_str.contains("__yiOutputRef"), "internal placeholder must NEVER be persisted to disk");
    let on_disk_val: Value = serde_json::from_str(&on_disk_str).unwrap();
    assert_eq!(on_disk_val["cells"][0]["outputs"][1]["data"]["image/png"], big_png_b64);
    assert_eq!(on_disk_val["cells"][2]["outputs"][1]["data"]["image/png"], big_png_b64);
    assert_eq!(on_disk_val["cells"][0]["outputs"][0]["text"], big_stdout);

    // Unresolved __yiOutputRef must fail with CONFLICT and leave disk untouched
    let mut bogus_nb = skinny_val.clone();
    bogus_nb["cells"][1]["outputs"][1]["data"]["image/png"]["__yiOutputRef"]["sha256"] =
        json!("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
    let unresolved = notes
        .engine
        .command(
            "notes.save",
            json!({
                "path": "Analysis.ipynb",
                "expectedEtag": new_etag,
                "raw": serde_json::to_string(&bogus_nb).unwrap(),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        unresolved.downcast_ref::<yi_proto::AppError>().map(|e| e.code),
        Some(yi_proto::error_codes::CONFLICT)
    );

    // 5. History output stripping (>32 KiB) & per-notebook history cap (<= 20)
    let hist = notes
        .engine
        .command("notes.history.list", json!({ "path": "Analysis.ipynb" }))
        .await
        .unwrap();
    let first_uid = hist["entries"][0]["undoId"].as_str().unwrap().to_string();
    let hist_entry = notes.engine.store.get_history(&first_uid).unwrap().unwrap();
    let stripped_before = hist_entry.before_raw.unwrap();
    assert!(
        stripped_before.contains("__yiHistoryStripped"),
        "outputs > 32 KiB must be stripped before storing in SQLite history"
    );
    assert!(stripped_before.len() < 8_000, "history snapshot should be compact");

    // Push 24 distinct AI saves on a small notebook and verify per-notebook history caps at 20
    let small_nb = crate::notebook::build_notebook_json(
        &[json!({ "cellType": "code", "source": "v = 0" })],
        Some("python"),
        None,
    )
    .unwrap();
    notes
        .engine
        .command("notes.create", json!({ "title": "HistCap", "docKind": "notebook", "raw": small_nb }))
        .await
        .unwrap();
    for i in 1..=24 {
        let next = crate::notebook::build_notebook_json(
            &[json!({ "cellType": "code", "source": format!("v = {i}") })],
            Some("python"),
            None,
        )
        .unwrap();
        notes
            .engine
            .cmd_save(&json!({ "path": "HistCap.ipynb", "raw": next }), "ai:local:s-cap")
            .unwrap();
    }
    let cap_hist = notes
        .engine
        .command("notes.history.list", json!({ "path": "HistCap.ipynb", "limit": 50 }))
        .await
        .unwrap();
    assert_eq!(
        cap_hist["entries"].as_array().unwrap().len(),
        crate::notebook::MAX_NOTEBOOK_HISTORY_PER_FILE
    );

    // 6. Export to Markdown saves PNG outputs into attachments folder and embeds ![output](relPath)
    let exported = notes
        .engine
        .command("notes.notebook.exportMarkdown", json!({ "path": "Analysis.ipynb" }))
        .await
        .unwrap();
    let exported_path = exported["note"]["meta"]["path"].as_str().unwrap().to_string();
    assert!(exported_path.ends_with(".md"));
    let assets = exported["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 2, "both code cells' PNG outputs should be saved to attachment folder");
    let asset0 = assets[0].as_str().unwrap();
    assert!(asset0.starts_with("attachments/"));
    assert!(root.join(asset0).is_file());
    let exported_md = exported["note"]["raw"].as_str().unwrap();
    assert!(exported_md.contains("```python"));
    assert!(exported_md.contains(&format!("![output]({asset0})")));
    assert!(exported_md.contains("# Revenue Notebook"));

    // 7. Extension preservation across duplicate, rename, delete, and restore for .ipynb
    let dup = notes
        .engine
        .command("notes.duplicate", json!({ "path": "HistCap.ipynb" }))
        .await
        .unwrap();
    assert_eq!(dup["note"]["meta"]["path"], "HistCap Copy.ipynb");
    let ren = notes
        .engine
        .command("notes.rename", json!({ "fromPath": "HistCap Copy.ipynb", "toPath": "HistCap Renamed" }))
        .await
        .unwrap();
    assert_eq!(ren["note"]["meta"]["path"], "HistCap Renamed.ipynb");
    let del = notes
        .engine
        .command("notes.delete", json!({ "path": "HistCap Renamed.ipynb" }))
        .await
        .unwrap();
    assert_eq!(del["deleted"], true);
    let restored = notes
        .engine
        .command("notes.restore", json!({ "path": ".trash/HistCap Renamed.ipynb" }))
        .await
        .unwrap();
    assert_eq!(restored["note"]["meta"]["path"], "HistCap Renamed.ipynb");
}

#[tokio::test]
async fn mcp_artifacts_grouping_notebooks_cell_images_and_instructions() {
    use base64::Engine as _;

    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();

    // 1. Verify ClientMcp.instructions gating and agent-agnostic copy
    let mut s_enabled = crate::types::NotesSettings::default();
    let spec_on = crate::mcp::client_mcp_spec("c-1", &s_enabled);
    let instr = spec_on.instructions.as_deref().expect("instructions should be present when enabled");
    assert!(instr.contains("create_artifact"));
    assert!(instr.contains("create_notebook"));
    assert!(instr.contains("markdownLink"));
    assert!(instr.contains("yi-note://"));
    assert!(instr.contains("offline"));

    s_enabled.artifact_enabled = false;
    assert!(crate::mcp::client_mcp_spec("c-1", &s_enabled).instructions.is_none());
    s_enabled.artifact_enabled = true;
    s_enabled.write_policy = "readonly".into();
    assert!(crate::mcp::client_mcp_spec("c-1", &s_enabled).instructions.is_none());

    // URL and Markdown link encoding helpers
    let url = crate::mcp::build_note_url("default", "AI Artifacts/my proj/Auth (v2).md");
    assert_eq!(url, "yi-note://default/AI%20Artifacts/my%20proj/Auth%20%28v2%29.md");
    let md_link = crate::mcp::build_markdown_link("Auth [v2]", "default", "AI Artifacts/my proj/Auth (v2).md");
    assert_eq!(md_link, "[Auth \\[v2\\]](yi-note://default/AI%20Artifacts/my%20proj/Auth%20%28v2%29.md)");

    // 2. create_artifact grouping: project -> date -> flat + top-level FIRST key "artifact" header
    let art_proj = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "projectName": "yi-console",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": {
                    "title": "Architecture Plan",
                    "artifactType": "plan",
                    "body": "# Architecture Plan\n\nInitial draft.\n"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(art_proj["isError"], false, "create_artifact failed: {art_proj}");
    let proj_text = art_proj["content"][0]["text"].as_str().unwrap();
    assert!(
        proj_text.trim_start().starts_with("{\n  \"artifact\":"),
        "artifact header must be the FIRST top-level key:\n{proj_text}"
    );
    let proj_json: Value = serde_json::from_str(proj_text).unwrap();
    assert_eq!(proj_json["artifact"]["path"], "AI Artifacts/yi-console/Architecture Plan.md");
    assert_eq!(proj_json["artifact"]["docKind"], "markdown");
    assert_eq!(proj_json["artifact"]["artifactType"], "plan");
    assert!(proj_json["artifact"]["noteUrl"].as_str().unwrap().starts_with("yi-note://default/"));
    assert!(proj_json["artifact"]["markdownLink"].as_str().unwrap().contains("yi-note://default/"));
    let links = notes
        .engine
        .command("notes.links.list", json!({ "path": "AI Artifacts/yi-console/Architecture Plan.md" }))
        .await
        .unwrap();
    assert_eq!(links["links"][0]["role"], "artifact");

    // Fallback to "General" when projectName is absent
    let art_gen = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "General Research", "body": "Notes\n" }
            }
        }),
    )
    .await
    .unwrap();
    let gen_json: Value = serde_json::from_str(art_gen["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(gen_json["artifact"]["path"], "AI Artifacts/General/General Research.md");

    // Date grouping
    notes
        .engine
        .command("notes.settings.set", json!({ "artifactGroupBy": "date" }))
        .await
        .unwrap();
    let art_date = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Daily Report", "body": "Summary\n" }
            }
        }),
    )
    .await
    .unwrap();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let date_json: Value = serde_json::from_str(art_date["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(date_json["artifact"]["path"], format!("AI Artifacts/{today}/Daily Report.md"));

    // Flat grouping
    notes
        .engine
        .command("notes.settings.set", json!({ "artifactGroupBy": "flat" }))
        .await
        .unwrap();
    let art_flat = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Flat Walkthrough", "body": "Steps\n" }
            }
        }),
    )
    .await
    .unwrap();
    let flat_json: Value = serde_json::from_str(art_flat["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(flat_json["artifact"]["path"], "AI Artifacts/Flat Walkthrough.md");

    // 3. create_notebook -> get (slim view omitting base64) -> get_cell_image -> update_notebook
    let chart_png = make_valid_png(1024);
    let chart_b64 = base64::engine::general_purpose::STANDARD.encode(&chart_png);
    let nb_create = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "tool": "notes_call",
            "arguments": {
                "action": "create_notebook",
                "args": {
                    "title": "Benchmarks",
                    "artifact": true,
                    "kernelLang": "python",
                    "cells": [
                        { "cellType": "markdown", "source": "# Benchmarks" },
                        {
                            "cellType": "code",
                            "source": "plot()",
                            "outputs": [{
                                "output_type": "display_data",
                                "metadata": {},
                                "data": { "image/png": chart_b64, "text/plain": "<Chart>" }
                            }]
                        }
                    ]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_create["isError"], false, "create_notebook failed: {nb_create}");
    let nb_text = nb_create["content"][0]["text"].as_str().unwrap();
    assert!(nb_text.trim_start().starts_with("{\n  \"artifact\":"));
    let nb_res: Value = serde_json::from_str(nb_text).unwrap();
    let nb_path = nb_res["artifact"]["path"].as_str().unwrap().to_string();
    assert_eq!(nb_path, "AI Artifacts/Benchmarks.ipynb");
    assert_eq!(nb_res["artifact"]["docKind"], "notebook");

    // MCP `get` on .ipynb returns slim summary WITHOUT base64 and WITH hasImageOutput + get_cell_image hint
    let nb_get = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "tool": "notes_call",
            "arguments": { "action": "get", "args": { "path": nb_path } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_get["isError"], false);
    let get_txt = nb_get["content"][0]["text"].as_str().unwrap();
    assert!(get_txt.trim_start().starts_with("{\n  \"artifact\":"));
    assert!(!get_txt.contains(&chart_b64), "slim MCP get must NOT dump base64 images");
    let get_json: Value = serde_json::from_str(get_txt).unwrap();
    assert_eq!(get_json["cells"][1]["hasImageOutput"], true);
    assert!(get_json["imageOutputsHint"].as_str().unwrap().contains("get_cell_image"));

    // MCP `get_cell_image` returns standard MCP image block
    let img_res = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "tool": "notes_call",
            "arguments": { "action": "get_cell_image", "args": { "path": nb_path, "cellIndex": 1, "outputIndex": 0 } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(img_res["isError"], false);
    assert_eq!(img_res["content"][1]["type"], "image");
    assert_eq!(img_res["content"][1]["mimeType"], "image/png");
    assert_eq!(img_res["content"][1]["data"], chart_b64);

    // MCP `update_notebook` applies insert_cell, update_cell, clear_outputs, delete_cell losslessly
    let nb_upd = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-art",
            "tool": "notes_call",
            "arguments": {
                "action": "update_notebook",
                "args": {
                    "path": nb_path,
                    "ops": [
                        { "op": "insert_cell", "cellIndex": 2, "cellType": "code", "source": "print('added')" },
                        { "op": "update_cell", "cellIndex": 0, "source": "# Benchmarks Updated" },
                        { "op": "clear_outputs", "cellIndex": 1 }
                    ]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_upd["isError"], false, "update_notebook failed: {nb_upd}");
    let upd_txt = nb_upd["content"][0]["text"].as_str().unwrap();
    assert!(upd_txt.trim_start().starts_with("{\n  \"artifact\":"));
    let upd_json: Value = serde_json::from_str(upd_txt).unwrap();
    assert_eq!(upd_json["cellCount"], 3);

    // Verify outputs cleared on cell 1 while cell 2 was added
    let nb_after = notes.engine.command("notes.get", json!({ "path": nb_path })).await.unwrap();
    let nb_after_val: Value = serde_json::from_str(nb_after["raw"].as_str().unwrap()).unwrap();
    assert_eq!(nb_after_val["cells"].as_array().unwrap().len(), 3);
    assert_eq!(nb_after_val["cells"][1]["outputs"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn plan_mode_artifacts_only_and_readonly_strict_precedence() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // Seed a normal user note and another session's artifact
    notes
        .engine
        .command("notes.create", json!({ "title": "User Normal Note", "body": "Keep untouched.\n" }))
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({ "folder": "AI Artifacts/General", "title": "Other Session Plan", "body": "Not yours.\n" }),
        )
        .await
        .unwrap();

    // 1. In plan mode (with default allowArtifactsInPlan=true, artifactWriteMode="direct"):
    //    creating and iterating own artifact succeeds; editing normal note, editing unowned artifact,
    //    escaping artifactFolder, regular create, link_session, and delete are all REFUSED.
    let created = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "projectName": "demo",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Implementation Plan", "artifactType": "plan", "body": "# Plan\nStep 1.\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(created["isError"], false, "plan mode create_artifact should succeed: {created}");
    let created_json: Value = serde_json::from_str(created["content"][0]["text"].as_str().unwrap()).unwrap();
    let own_path = created_json["artifact"]["path"].as_str().unwrap().to_string();
    assert_eq!(own_path, "AI Artifacts/demo/Implementation Plan.md");

    // Iterating own artifact in plan mode succeeds
    let patched = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_text",
                "args": { "path": own_path, "oldText": "Step 1.", "newText": "Step 1 revised." }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(patched["isError"], false, "plan mode patch_text on own artifact should succeed: {patched}");

    // Refuses editing user's normal note
    let edit_normal = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_text",
                "args": { "path": "User Normal Note.md", "oldText": "Keep untouched.", "newText": "Hacked" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(edit_normal["isError"], true);

    // Refuses editing another session's unowned artifact even inside AI Artifacts/
    let edit_other = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_text",
                "args": { "path": "AI Artifacts/General/Other Session Plan.md", "oldText": "Not yours.", "newText": "Stolen" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(edit_other["isError"], true);

    // Refuses escaping artifact_folder via explicit `folder`
    let escape_folder = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Escape", "folder": "OutsideFolder", "body": "Nope\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(escape_folder["isError"], true);

    // Refuses regular create and delete in plan mode
    let reg_create = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": { "action": "create", "args": { "title": "Sneaky", "body": "Nope\n" } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(reg_create["isError"], true);

    let del_own = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": { "action": "delete", "args": { "path": own_path } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(del_own["isError"], true);

    // Refuses secrets in plan mode too
    let secret_art = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Leaky Plan", "body": "token = ghp_1234567890abcdefghijklmnop\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(secret_art["isError"], true);

    // 2. readOnlyReview == true ALWAYS takes strict precedence over artifactWriteMode == "direct"
    let review_blocked = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-review",
            "permissionMode": "plan",
            "readOnlyReview": true,
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Review Note", "body": "Should fail\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(review_blocked["isError"], true);

    // 2b. Read-only collab Worker (`collab.readOnly == true`) observed via session.updated MUST be strictly ReadOnly
    // even in plan mode with allowArtifactsInPlan=true, artifactWriteMode=direct, and a legacy readOnlyReview=false hint.
    notes.engine.observe(
        "local",
        "session.updated",
        &json!({
            "id": "s-collab-ro",
            "title": "RO Worker",
            "tool": "claude",
            "permissionMode": "plan",
            "collab": {
                "runId": "r1",
                "taskId": "t1",
                "attemptId": "a1",
                "attemptNo": 1,
                "coordinatorPrincipalId": "session:p1",
                "readOnly": true
            }
        }),
    );
    let ro_worker_blocked = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-collab-ro",
            "permissionMode": "plan",
            "readOnlyReview": false,
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Blocked Worker Artifact", "body": "Should fail\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(ro_worker_blocked["isError"], true);

    // 3. writePolicy == "readonly" ALWAYS takes strict precedence over artifactWriteMode == "direct"
    notes
        .engine
        .command(
            "notes.settings.set",
            json!({ "writePolicy": "readonly", "artifactWriteMode": "direct" }),
        )
        .await
        .unwrap();
    let ro_blocked = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-normal",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Blocked Artifact", "body": "Should fail\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(ro_blocked["isError"], true);

    // 4. allowArtifactsInPlan == false disables plan-mode artifact writes
    notes
        .engine
        .command(
            "notes.settings.set",
            json!({ "writePolicy": "direct", "allowArtifactsInPlan": false }),
        )
        .await
        .unwrap();
    let plan_off = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-off",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Disallowed Plan", "body": "Should fail\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(plan_off["isError"], true);
}

#[tokio::test]
async fn confirm_mode_closure_stacking_preview_backfill_and_conflict() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();
    let root = data_dir.join("notes");

    // Enable confirm mode AND artifactWriteMode = "followPolicy"
    let saved_settings = notes
        .engine
        .command(
            "notes.settings.set",
            json!({
                "writePolicy": "confirm",
                "artifactWriteMode": "followPolicy",
                "artifactFolder": "AI Artifacts",
                "artifactGroupBy": "project",
                "allowArtifactsInPlan": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved_settings["artifactWriteMode"], "followPolicy");

    // 1. Staged create_artifact in plan mode -> returns artifact link header + pendingId, does NOT write disk
    let c1 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-conf",
            "permissionMode": "plan",
            "projectName": "alpha",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Launch Plan", "artifactType": "plan", "body": "# Launch Plan\nPhase 1 draft.\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(c1["isError"], false, "staged create_artifact failed: {c1}");
    let c1_json: Value = serde_json::from_str(c1["content"][0]["text"].as_str().unwrap()).unwrap();
    let staged_path = c1_json["artifact"]["path"].as_str().unwrap().to_string();
    let pid1 = c1_json["pendingId"].as_str().unwrap().to_string();
    assert_eq!(staged_path, "AI Artifacts/alpha/Launch Plan.md");
    assert!(!root.join(&staged_path).exists());

    // 2. Second same-title create_artifact avoids colliding with queued pending write!
    let c2 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-conf",
            "permissionMode": "plan",
            "projectName": "alpha",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Launch Plan", "artifactType": "plan", "body": "# Launch Plan 2\n" }
            }
        }),
    )
    .await
    .unwrap();
    let c2_json: Value = serde_json::from_str(c2["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(c2_json["artifact"]["path"], "AI Artifacts/alpha/Launch Plan 2.md");

    // 3. Consecutive patch_text stacks cleanly onto staged `create` WITHOUT NOT_FOUND!
    let p1 = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-conf",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_text",
                "args": { "path": staged_path, "oldText": "Phase 1 draft.", "newText": "Phase 1 finalized." }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(p1["isError"], false, "stacked patch_text on staged create failed: {p1}");
    let p1_json: Value = serde_json::from_str(p1["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(p1_json["pendingId"], pid1, "must reuse same pending write entry");
    assert!(p1_json["artifact"]["noteUrl"].as_str().unwrap().contains("Launch%20Plan.md"));

    // 4. notes.get without includePendingCreate -> NOT_FOUND; WITH includePendingCreate=true -> synthetic preview + pendingCreate!
    assert!(
        notes
            .engine
            .command("notes.get", json!({ "path": staged_path }))
            .await
            .is_err()
    );
    let preview = notes
        .engine
        .command("notes.get", json!({ "path": staged_path, "includePendingCreate": true }))
        .await
        .unwrap();
    assert!(preview["body"].as_str().unwrap().contains("Phase 1 finalized."));
    assert_eq!(preview["pendingCreate"]["pendingId"], pid1);
    assert_eq!(preview["pendingCreate"]["op"], "create");
    assert_eq!(preview["pendingCreate"]["linkRole"], "artifact");
    assert_eq!(preview["pendingCreate"]["docKind"], "markdown");

    // 5. If a same-name file appeared on disk before approval, resolvePending MUST return CONFLICT (no silent rename!)
    let target_full = root.join(&staged_path);
    std::fs::create_dir_all(target_full.parent().unwrap()).unwrap();
    std::fs::write(&target_full, "Pre-existing colliding file\n").unwrap();
    let conflict_err = notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid1, "approve": true }))
        .await
        .unwrap_err();
    assert_eq!(
        conflict_err.downcast_ref::<yi_proto::AppError>().map(|e| e.code),
        Some(yi_proto::error_codes::CONFLICT)
    );
    // Pending proposal must still be preserved and no "Launch Plan 2.md" created on disk
    assert!(!root.join("AI Artifacts/alpha/Launch Plan 2.md").exists());
    assert!(notes.engine.store.get_pending(&pid1).unwrap().is_some());

    // Remove the colliding file -> approval succeeds at EXACT path AND backfills note_sessions(role="artifact")!
    std::fs::remove_file(&target_full).unwrap();
    let approved = notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid1, "approve": true }))
        .await
        .unwrap();
    assert_eq!(approved["applied"], true);
    assert_eq!(approved["result"]["note"]["meta"]["path"], staged_path);
    assert!(std::fs::read_to_string(&target_full).unwrap().contains("Phase 1 finalized."));

    let links = notes
        .engine
        .command("notes.links.list", json!({ "path": staged_path }))
        .await
        .unwrap();
    let link_arr = links["links"].as_array().unwrap();
    assert_eq!(link_arr.len(), 1);
    assert_eq!(link_arr[0]["role"], "artifact");
    assert_eq!(link_arr[0]["sessionId"], "s-conf");
}

#[tokio::test]
async fn review_fixes_utf8_cjk_ext_stripping_wikilinks_and_create_notebook_defaults() {
    // 1. Blocker #1: UTF-8 multi-byte titles whose byte_len - 3 or byte_len - 6 lands mid-char must never panic
    let plan_cjk = "\u{65b9}\u{6848}v1"; // 8 bytes (len - 6 = 2, inside 3-byte char)
    let analysis_cjk = "\u{5206}\u{6790}1"; // 7 bytes (len - 6 = 1, inside 3-byte char)
    let mid_cjk = "\u{4e2d}a"; // 4 bytes (len - 3 = 1, inside 3-byte char)

    assert_eq!(crate::notebook::strip_notebook_ext(plan_cjk), plan_cjk);
    assert_eq!(crate::notebook::strip_notebook_ext(analysis_cjk), analysis_cjk);
    assert_eq!(crate::notebook::strip_notebook_ext(mid_cjk), mid_cjk);
    assert_eq!(crate::notebook::strip_notebook_ext(&format!("{analysis_cjk}.IPYNB")), analysis_cjk);
    assert_eq!(crate::vault::strip_note_ext(plan_cjk), plan_cjk);
    assert_eq!(crate::vault::strip_note_ext(analysis_cjk), analysis_cjk);
    assert_eq!(crate::vault::strip_note_ext(mid_cjk), mid_cjk);
    assert_eq!(crate::vault::strip_note_ext(&format!("{mid_cjk}.MD")), mid_cjk);
    assert_eq!(crate::vault::strip_note_ext(&format!("{analysis_cjk}.ipynb")), analysis_cjk);

    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // create_artifact & create_notebook with CJK titles + default artifact=true when folder omitted (Major #5)
    let art = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-cjk",
            "projectName": "proj",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": plan_cjk, "body": format!("# {plan_cjk}\n\nSee [[{analysis_cjk}]] and [[{mid_cjk}]].\n") }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(art["isError"], false, "CJK create_artifact failed: {art}");
    let art_json: Value = serde_json::from_str(art["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(art_json["artifact"]["path"], format!("AI Artifacts/proj/{plan_cjk}.md"));

    // create_notebook with omitted `artifact` and omitted `folder` defaults to artifact under AI Artifacts/
    let nb_default = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-cjk",
            "projectName": "proj",
            "tool": "notes_call",
            "arguments": {
                "action": "create_notebook",
                "args": {
                    "title": analysis_cjk,
                    "cells": [{ "cellType": "markdown", "source": format!("# {analysis_cjk}") }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_default["isError"], false, "CJK create_notebook failed: {nb_default}");
    let nb_def_json: Value = serde_json::from_str(nb_default["content"][0]["text"].as_str().unwrap()).unwrap();
    let nb_art_path = nb_def_json["artifact"]["path"].as_str().unwrap().to_string();
    assert_eq!(nb_art_path, format!("AI Artifacts/proj/{analysis_cjk}.ipynb"));
    let nb_links = notes.engine.command("notes.links.list", json!({ "path": nb_art_path })).await.unwrap();
    assert_eq!(nb_links["links"][0]["role"], "artifact");

    // create_notebook with explicit `artifact: false` respects non-artifact routing
    let nb_non_art = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-cjk",
            "tool": "notes_call",
            "arguments": {
                "action": "create_notebook",
                "args": {
                    "title": mid_cjk,
                    "artifact": false,
                    "folder": "Research",
                    "cells": [{ "cellType": "code", "source": "x = 1" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_non_art["isError"], false);
    let nb_na_json: Value = serde_json::from_str(nb_non_art["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(nb_na_json["artifact"]["path"], format!("Research/{mid_cjk}.ipynb"));

    // Wikilinks from CJK Markdown note resolve both CJK notebooks cleanly
    let art_detail = notes
        .engine
        .command("notes.get", json!({ "path": format!("AI Artifacts/proj/{plan_cjk}.md") }))
        .await
        .unwrap();
    let outlinks = art_detail["outlinks"].as_array().unwrap();
    assert_eq!(outlinks[0]["resolvedPath"], nb_art_path);
    assert_eq!(outlinks[1]["resolvedPath"], format!("Research/{mid_cjk}.ipynb"));

    // Verify ClientMcp.instructions explicitly mentions `artifact: true` for create_notebook
    let spec = crate::mcp::client_mcp_spec("c-1", &crate::types::NotesSettings::default());
    assert!(spec.instructions.as_deref().unwrap().contains("artifact: true"));
}

#[tokio::test]
async fn review_fixes_notebook_undo_and_history_restore_never_leak_stripped_markers() {
    use base64::Engine as _;

    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();
    let root = data_dir.join("notes");

    let big_png = make_valid_png(48 * 1024); // ~64 KiB base64 (> 32 KiB history strip threshold)
    let big_png_b64 = base64::engine::general_purpose::STANDARD.encode(&big_png);
    let big_stderr = format!("warn: {}\n", "w".repeat(40 * 1024));
    let big_tb = vec![format!("Traceback: {}", "t".repeat(40 * 1024))];

    let v1_json = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": { "kernelspec": { "display_name": "Python 3", "language": "python", "name": "python3" } },
        "cells": [
            { "id": "c-md", "cell_type": "markdown", "metadata": {}, "source": ["# Version 1\n"] },
            {
                "id": "c-code",
                "cell_type": "code",
                "metadata": {},
                "execution_count": 1,
                "source": ["draw()\n"],
                "outputs": [
                    { "output_type": "stream", "name": "stderr", "text": big_stderr },
                    { "output_type": "error", "ename": "RuntimeError", "evalue": "boom", "traceback": big_tb },
                    { "output_type": "display_data", "metadata": {}, "data": { "image/png": big_png_b64 } }
                ]
            }
        ]
    });
    std::fs::write(root.join("UndoNB.ipynb"), serde_json::to_string_pretty(&v1_json).unwrap()).unwrap();
    notes.engine.command("notes.list", json!({ "refresh": true })).await.unwrap();

    // 1. Edit only markdown cell (leaving >32 KiB PNG/stderr/traceback untouched on disk) -> save -> undo
    let mut v2_json = v1_json.clone();
    v2_json["cells"][0]["source"] = json!(["# Version 2\n"]);
    let save_v2 = notes
        .engine
        .cmd_save(
            &json!({ "path": "UndoNB.ipynb", "raw": serde_json::to_string_pretty(&v2_json).unwrap() }),
            "ai:local:s-undo",
        )
        .unwrap();
    let uid_v2 = save_v2["undoId"].as_str().unwrap().to_string();

    // Verify SQLite history snapshot stripped >32 KiB outputs with sha256
    let rec = notes.engine.store.get_history(&uid_v2).unwrap().unwrap();
    let before_snap = rec.before_raw.unwrap();
    assert!(before_snap.contains("__yiHistoryStripped"));
    assert!(before_snap.contains("\"sha256\""));

    // Undo MUST restore markdown to "# Version 1", preserve exact untouched PNG/stderr/traceback, and emit ZERO __yiHistoryStripped
    notes.engine.command("notes.undo", json!({ "undoId": uid_v2 })).await.unwrap();
    let disk_after_undo = std::fs::read_to_string(root.join("UndoNB.ipynb")).unwrap();
    assert!(!disk_after_undo.contains("__yiHistoryStripped"), "undo must never leak __yiHistoryStripped to disk");
    let undo_val: Value = serde_json::from_str(&disk_after_undo).unwrap();
    assert_eq!(undo_val["cells"][0]["source"], json!(["# Version 1\n"]));
    assert_eq!(undo_val["cells"][1]["outputs"][2]["data"]["image/png"], big_png_b64);
    assert_eq!(undo_val["cells"][1]["outputs"][0]["text"], big_stderr);
    assert_eq!(undo_val["cells"][1]["outputs"][1]["traceback"], json!(big_tb));

    // 2. Now clear all outputs (so PNG/stderr/traceback are NO LONGER on disk), save, then history.restore back to v1!
    let mut v3_cleared = v1_json.clone();
    v3_cleared["cells"][0]["source"] = json!(["# Version 3 Cleared\n"]);
    v3_cleared["cells"][1]["outputs"] = json!([]);
    let save_v3 = notes
        .engine
        .cmd_save(
            &json!({ "path": "UndoNB.ipynb", "raw": serde_json::to_string_pretty(&v3_cleared).unwrap() }),
            "ai:local:s-undo",
        )
        .unwrap();
    let uid_v3 = save_v3["undoId"].as_str().unwrap().to_string();

    let restored = notes
        .engine
        .command("notes.history.restore", json!({ "undoId": uid_v3 }))
        .await
        .unwrap();
    assert_eq!(restored["note"]["meta"]["path"], "UndoNB.ipynb");
    let disk_after_restore = std::fs::read_to_string(root.join("UndoNB.ipynb")).unwrap();
    assert!(
        !disk_after_restore.contains("__yiHistoryStripped"),
        "history.restore must never leak __yiHistoryStripped to disk"
    );
    let rest_val: Value = serde_json::from_str(&disk_after_restore).unwrap();
    assert_eq!(rest_val["cells"][0]["source"], json!(["# Version 1\n"]));
    // Stripped image/png key removed and replaced with valid nbformat text/plain notice
    assert!(rest_val["cells"][1]["outputs"][2]["data"].get("image/png").is_none());
    let notice = crate::notebook::normalize_source_text(
        rest_val["cells"][1]["outputs"][2]["data"].get("text/plain"),
    );
    assert!(notice.contains("Output omitted from history snapshot"));
    assert!(rest_val["cells"][1]["outputs"][0]["text"].is_array());
    assert!(rest_val["cells"][1]["outputs"][1]["traceback"].is_array());
}

#[tokio::test]
async fn review_fixes_plan_mode_notebook_board_ownership_and_hidden_folder() {
    use base64::Engine as _;
    use std::sync::Mutex as StdMutex;

    let tmp = TempDir::new().unwrap();
    let engine_slot: Arc<StdMutex<Option<Arc<crate::engine::Engine>>>> = Arc::new(StdMutex::new(None));
    let slot_cb = engine_slot.clone();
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
            if let Some(eng) = eng {
                tokio::spawn(async move {
                    let png = crate::board::encode_test_excalidraw_png(&sample_board_scene("Session Board", false), true);
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                    let _ = eng
                        .command("notes.boardRenderResult", json!({ "reqId": req_id, "ok": true, "dataBase64": b64 }))
                        .await;
                });
            }
        }),
    );
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();
    *engine_slot.lock().unwrap() = Some(notes.engine.clone());
    notes
        .engine
        .command("notes.boardBridgeReady", json!({ "clientKey": "plan-ui", "ready": true }))
        .await
        .unwrap();

    // 1. Minor #8: reject hidden dot-subfolder inside artifactFolder
    let hidden_art = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": { "title": "Hidden", "folder": "AI Artifacts/.secret", "body": "Nope\n" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(hidden_art["isError"], true);

    // 2. Plan mode create_notebook -> update_notebook -> undo
    let nb_c = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "projectName": "demo",
            "tool": "notes_call",
            "arguments": {
                "action": "create_notebook",
                "args": { "title": "PlanNB", "cells": [{ "cellType": "code", "source": "a = 1" }] }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_c["isError"], false, "plan create_notebook failed: {nb_c}");
    let nb_path = serde_json::from_str::<Value>(nb_c["content"][0]["text"].as_str().unwrap()).unwrap()["artifact"]["path"]
        .as_str()
        .unwrap()
        .to_string();

    let nb_u = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "update_notebook",
                "args": { "path": nb_path, "op": "update_cell", "cellIndex": 0, "source": "a = 2" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_u["isError"], false, "plan update_notebook failed: {nb_u}");
    let nb_undo_id = serde_json::from_str::<Value>(nb_u["content"][0]["text"].as_str().unwrap()).unwrap()["undoId"]
        .as_str()
        .unwrap()
        .to_string();
    let nb_undone = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": { "action": "undo", "args": { "undoId": nb_undo_id } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(nb_undone["isError"], false, "plan undo on own notebook failed: {nb_undone}");

    // 3. Major #3: upload an existing user whiteboard; plan-mode AI embeds it into its own artifact,
    //    then tries patch_board -> MUST be blocked because the board was not created by this session!
    let user_png = crate::board::encode_test_excalidraw_png(&sample_board_scene("User Private Board", false), true);
    let up = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({
                "filename": "user-board.excalidraw.png",
                "dataBase64": base64::engine::general_purpose::STANDARD.encode(&user_png),
            }),
        )
        .await
        .unwrap();
    let user_board_rel = up["relPath"].as_str().unwrap().to_string();

    let plan_art = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "projectName": "demo",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": {
                    "title": "Board Host",
                    "body": format!("# Board Host\n\n![Borrowed]({user_board_rel})\n")
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(plan_art["isError"], false);
    let art_path = serde_json::from_str::<Value>(plan_art["content"][0]["text"].as_str().unwrap()).unwrap()["artifact"]["path"]
        .as_str()
        .unwrap()
        .to_string();

    let hijack_patch = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_board",
                "args": {
                    "notePath": art_path,
                    "relPath": user_board_rel,
                    "ops": [{ "op": "update_label", "id": "n-start", "text": "Hijacked" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(hijack_patch["isError"], true, "plan mode must block patching user-owned board even if embedded in artifact");

    // Creating a board in this plan session's own artifact and then patching THAT board MUST succeed
    let own_board = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "create_board",
                "args": { "notePath": art_path, "mermaid": "flowchart TD\nA-->B" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(own_board["isError"], false, "plan create_board failed: {own_board}");
    let own_board_rel = serde_json::from_str::<Value>(own_board["content"][0]["text"].as_str().unwrap()).unwrap()["relPath"]
        .as_str()
        .unwrap()
        .to_string();

    let own_patch = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-nb",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_board",
                "args": {
                    "notePath": art_path,
                    "relPath": own_board_rel,
                    "ops": [{ "op": "update_label", "id": "n-start", "text": "Allowed Edit" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(own_patch["isError"], false, "plan patch_board on session-created board should succeed: {own_patch}");
}

#[tokio::test]
async fn review_fixes_confirm_notebook_detached_diff_size_caps_rename_wikilinks_and_secrets() {
    use base64::Engine as _;

    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();
    let root = data_dir.join("notes");

    // 1. Major #4 + Minor #12: confirm-mode update_notebook detaches >128 KiB disk outputs into __yiOutputRef,
    //    writes a structural cell-level diff summary, and rehydrates losslessly on approval!
    let big_png = make_valid_png(120 * 1024);
    let big_png_b64 = base64::engine::general_purpose::STANDARD.encode(&big_png);
    let big_stderr = format!("err: {}\n", "e".repeat(140 * 1024));
    let big_tb = vec![format!("Traceback: {}", "z".repeat(140 * 1024))];

    let nb_disk = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": { "kernelspec": { "display_name": "Python 3", "language": "python", "name": "python3" } },
        "cells": [
            { "id": "cell-0", "cell_type": "markdown", "metadata": {}, "source": ["# ChartBook\n"] },
            {
                "id": "cell-1",
                "cell_type": "code",
                "metadata": {},
                "execution_count": 1,
                "source": ["run()\n"],
                "outputs": [
                    { "output_type": "stream", "name": "stderr", "text": big_stderr },
                    { "output_type": "error", "ename": "ValueError", "evalue": "bad", "traceback": big_tb },
                    { "output_type": "display_data", "metadata": {}, "data": { "image/png": big_png_b64 } }
                ]
            }
        ]
    });
    std::fs::write(root.join("ChartBook.ipynb"), serde_json::to_string_pretty(&nb_disk).unwrap()).unwrap();
    notes.engine.command("notes.list", json!({ "refresh": true })).await.unwrap();

    notes
        .engine
        .command(
            "notes.settings.set",
            json!({ "writePolicy": "confirm", "artifactWriteMode": "followPolicy" }),
        )
        .await
        .unwrap();

    let upd = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-nb-conf",
            "tool": "notes_call",
            "arguments": {
                "action": "update_notebook",
                "args": {
                    "path": "ChartBook.ipynb",
                    "ops": [
                        { "op": "update_cell", "cellIndex": 0, "source": "# ChartBook Updated\n" },
                        { "op": "insert_cell", "cellIndex": 2, "cellType": "code", "source": "print('new')" }
                    ]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(upd["isError"], false, "confirm update_notebook failed: {upd}");
    let upd_json: Value = serde_json::from_str(upd["content"][0]["text"].as_str().unwrap()).unwrap();
    let pid = upd_json["pendingId"].as_str().unwrap().to_string();

    let pw = notes.engine.store.get_pending(&pid).unwrap().unwrap();
    let staged = pw.proposed_raw.unwrap();
    assert!(staged.len() < 10_000, "confirm-mode pending_writes.proposed_raw must detach untouched disk outputs, got {} bytes", staged.len());
    assert!(staged.contains("__yiOutputRef"));
    assert!(staged.contains("c1-o0-stream_stderr"));
    assert!(staged.contains("c1-o1-error_traceback"));
    assert!(staged.contains("c1-o2-image_png"));
    assert!(!staged.contains(&big_png_b64));
    assert!(pw.summary.contains("Notebook diff:"), "expected structural diff summary, got: {}", pw.summary);
    assert!(pw.summary.contains("+1 cell") && pw.summary.contains("1 edited"), "unexpected summary: {}", pw.summary);

    // Approving rehydrates ALL >128 KiB outputs losslessly to disk
    notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid, "approve": true }))
        .await
        .unwrap();
    let after_str = std::fs::read_to_string(root.join("ChartBook.ipynb")).unwrap();
    assert!(!after_str.contains("__yiOutputRef"));
    let after_val: Value = serde_json::from_str(&after_str).unwrap();
    assert_eq!(after_val["cells"].as_array().unwrap().len(), 3);
    assert_eq!(after_val["cells"][1]["outputs"][0]["text"], big_stderr);
    assert_eq!(after_val["cells"][1]["outputs"][1]["traceback"], json!(big_tb));
    assert_eq!(after_val["cells"][1]["outputs"][2]["data"]["image/png"], big_png_b64);

    // 2. Minor #7: confirm-mode Markdown create/update enforces MAX_NOTE_BYTES before staging
    let huge_md = "x".repeat(crate::vault::MAX_NOTE_BYTES + 128);
    let too_big_create = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-nb-conf",
            "tool": "notes_call",
            "arguments": { "action": "create", "args": { "title": "Oversized", "body": huge_md } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(too_big_create["isError"], true);

    // 3. Minor #11: renaming .ipynb rewrites [[wikilinks]] in Markdown notes
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Index",
                "body": "See [[ChartBook]] and [[ChartBook.ipynb|My Chart]] and `[[ChartBook]]`.\n"
            }),
        )
        .await
        .unwrap();
    let ren = notes
        .engine
        .command("notes.rename", json!({ "fromPath": "ChartBook.ipynb", "toPath": "ChartBook V2.ipynb" }))
        .await
        .unwrap();
    assert_eq!(ren["updatedLinks"], 1);
    let idx_note = notes.engine.command("notes.get", json!({ "path": "Index.md" })).await.unwrap();
    assert_eq!(
        idx_note["body"].as_str().unwrap(),
        "See [[ChartBook V2]] and [[ChartBook V2.ipynb|My Chart]] and `[[ChartBook]]`.\n"
    );

    // 4. Minor #10: .ipynb secret scanner catches secrets in text/html outputs AND cell.metadata
    notes.engine.command("notes.settings.set", json!({ "writePolicy": "direct" })).await.unwrap();
    let html_secret = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-sec",
            "tool": "notes_call",
            "arguments": {
                "action": "create_notebook",
                "args": {
                    "title": "LeakyHtml",
                    "cells": [{
                        "cellType": "code",
                        "source": "display()",
                        "outputs": [{
                            "output_type": "display_data",
                            "metadata": {},
                            "data": { "text/html": "<p>ghp_1234567890abcdefghijklmnop</p>" }
                        }]
                    }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(html_secret["isError"], true, "secret in text/html output must be rejected");

    let meta_secret = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-sec",
            "tool": "notes_call",
            "arguments": {
                "action": "create_notebook",
                "args": {
                    "title": "LeakyMeta",
                    "cells": [{
                        "cellType": "code",
                        "source": "pass",
                        "metadata": { "token": "sk-ant-1234567890abcdefghij" }
                    }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(meta_secret["isError"], true, "secret in cell.metadata must be rejected");
}

#[tokio::test]
async fn html_artifact_lifecycle_indexing_mcp_and_plan_mode() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // 1. Direct user creation with docKind="html", indexing (<title>, outline, script-stripped search), rename, duplicate, delete & restore
    let created = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "folder": "Demos",
                "title": "Interactive Dashboard",
                "docKind": "html",
                "html": "<!doctype html><html><head><title>Metrics Hub</title><meta name=\"keywords\" content=\"viz, metrics\"><style>.hidden{display:none}</style></head><body><h1>Latency Dashboard</h1><h2>Region Breakdown</h2><p>Visible KPI prose</p><script>const secretVarName = 'ignoreInSearch';</script></body></html>"
            }),
        )
        .await
        .unwrap();
    let path = created["note"]["meta"]["path"].as_str().unwrap().to_string();
    assert_eq!(path, "Demos/Interactive Dashboard.html");
    assert_eq!(created["note"]["meta"]["docKind"], "html");
    assert_eq!(created["note"]["meta"]["title"], "Metrics Hub");
    assert_eq!(created["note"]["outline"].as_array().unwrap().len(), 2);

    // Search hits body text ("Visible KPI") and does NOT pollute with <script> tokens
    let hit = notes
        .engine
        .command("notes.search", json!({ "vaultId": "default", "query": "Visible KPI" }))
        .await
        .unwrap();
    assert!(hit["hits"].as_array().unwrap().iter().any(|h| h["meta"]["path"] == path));
    let no_script_hit = notes
        .engine
        .command("notes.search", json!({ "vaultId": "default", "query": "ignoreInSearch" }))
        .await
        .unwrap();
    assert!(no_script_hit["hits"].as_array().unwrap().is_empty());

    // Rename preserves .html and forbids cross-extension rename to .md
    let bad_ren = notes
        .engine
        .command(
            "notes.rename",
            json!({ "vaultId": "default", "fromPath": path, "toPath": "Demos/Wrong.md" }),
        )
        .await;
    assert!(bad_ren.is_err());
    let ren = notes
        .engine
        .command(
            "notes.rename",
            json!({ "vaultId": "default", "fromPath": path, "toPath": "Demos/Metrics Hub" }),
        )
        .await
        .unwrap();
    let new_path = ren["note"]["meta"]["path"].as_str().unwrap().to_string();
    assert_eq!(new_path, "Demos/Metrics Hub.html");

    // 2. MCP create_html AND create_artifact(format="html") in plan mode (ArtifactsOnly) + patch_text + update without YAML corruption
    let plan_html = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-html",
            "permissionMode": "plan",
            "projectName": "demo-app",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": {
                    "title": "System Topology",
                    "format": "html",
                    "artifactType": "prototype",
                    "html": "<!doctype html><html><head></head><body><h1>Topology v1</h1></body></html>"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(plan_html["isError"], false, "plan_html failed: {plan_html}");
    let art_resp: Value = serde_json::from_str(plan_html["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(art_resp["artifact"]["docKind"], "html");
    assert_eq!(art_resp["artifact"]["artifactType"], "prototype");
    let art_path = art_resp["artifact"]["path"].as_str().unwrap().to_string();
    assert!(art_path.starts_with("AI Artifacts/demo-app/"));
    assert!(art_path.ends_with(".html"));

    // patch_text works on .html artifact in plan mode and never injects YAML frontmatter
    let patched = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-plan-html",
            "permissionMode": "plan",
            "tool": "notes_call",
            "arguments": {
                "action": "patch_text",
                "args": {
                    "path": art_path,
                    "oldText": "<h1>Topology v1</h1>",
                    "newText": "<h1>Topology v2</h1>"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(patched["isError"], false, "patch_text failed: {patched}");
    let got = notes
        .engine
        .command("notes.get", json!({ "vaultId": "default", "path": art_path }))
        .await
        .unwrap();
    let raw_after = got["raw"].as_str().unwrap();
    assert!(raw_after.contains("<h1>Topology v2</h1>"));
    assert!(raw_after.contains("name=\"yi-artifact-type\" content=\"prototype\""));
    assert!(!raw_after.starts_with("---"), "HTML artifact must never gain YAML frontmatter");

    // 3. Confirm mode queues HTML pending create + approves cleanly with artifact session link
    notes
        .engine
        .command(
            "notes.settings.set",
            json!({ "writePolicy": "confirm", "artifactWriteMode": "followPolicy" }),
        )
        .await
        .unwrap();
    let staged = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-confirm-html",
            "projectName": "demo-app",
            "tool": "notes_call",
            "arguments": {
                "action": "create_html",
                "args": {
                    "title": "Release Report",
                    "artifactType": "dashboard",
                    "html": "<!doctype html><html><body><h1>Release Q4</h1></body></html>"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(staged["isError"], false);
    let staged_json: Value = serde_json::from_str(staged["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(staged_json["status"], "pending_confirmation");
    assert_eq!(staged_json["artifact"]["docKind"], "html");
    let pid = staged_json["pendingId"].as_str().unwrap().to_string();

    let approved = notes
        .engine
        .command("notes.resolvePending", json!({ "pendingId": pid, "approve": true }))
        .await
        .unwrap();
    assert_eq!(approved["applied"], true);
    assert_eq!(approved["result"]["note"]["meta"]["docKind"], "html");
    assert_eq!(approved["result"]["note"]["meta"]["artifactType"], "dashboard");

    // 4. Secret scanner blocks leaked credentials inside HTML artifacts
    let secret_html = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-sec-html",
            "tool": "notes_call",
            "arguments": {
                "action": "create_html",
                "args": {
                    "title": "Leaky",
                    "html": "<script>const k = 'ghp_1234567890abcdefghijklmnop';</script>"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(secret_html["isError"], true);
}

#[tokio::test]
async fn inline_review_regression_security_html_notebook_and_wikilinks() {
    use base64::Engine as _;

    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let data_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &data_dir, "TestPC").unwrap();
    let root = data_dir.join("notes");

    // ri-0: notes_call(action="create") must reject html/cells/non-markdown docKind and never bypass secret check
    let leak_via_html = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-rev-0",
            "tool": "notes_call",
            "arguments": {
                "action": "create",
                "args": {
                    "title": "leak.html",
                    "html": "<script>const k = 'ghp_1234567890abcdefghijklmnop';</script>"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(leak_via_html["isError"], true, "create must reject 'html' field");
    assert!(!root.join("leak.html").exists());

    let leak_via_doc_kind = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-rev-0",
            "tool": "notes_call",
            "arguments": {
                "action": "create",
                "args": {
                    "title": "sneaky",
                    "docKind": "notebook",
                    "body": "ok"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(leak_via_doc_kind["isError"], true, "create must reject non-markdown docKind");

    // ri-12: explicit docKind="markdown" or format="markdown" must NOT be hijacked by .html/.ipynb suffix
    let explicit_md = notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "demo.html",
                "docKind": "markdown",
                "body": "# Markdown titled demo.html\n"
            }),
        )
        .await
        .unwrap();
    assert_eq!(explicit_md["note"]["meta"]["docKind"], "markdown");
    assert!(explicit_md["note"]["meta"]["path"].as_str().unwrap().ends_with(".md"));

    let art_md = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-rev-12",
            "tool": "notes_call",
            "arguments": {
                "action": "create_artifact",
                "args": {
                    "title": "report.html",
                    "format": "markdown",
                    "body": "# Explicit Markdown\n"
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(art_md["isError"], false);
    let art_md_json: Value = serde_json::from_str(art_md["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(art_md_json["artifact"]["docKind"], "markdown");

    // ri-1: repeated __yiOutputRef placeholders exceeding 20 MiB must abort early with notes.notebookTooLarge
    let big_blob = "A".repeat(3 * 1024 * 1024);
    let disk_nb = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [{
            "id": "c0",
            "cell_type": "code",
            "execution_count": 1,
            "metadata": {},
            "source": ["x = 1\n"],
            "outputs": [{
                "output_type": "display_data",
                "metadata": {},
                "data": { "image/png": big_blob }
            }]
        }]
    });
    let disk_nb_str = serde_json::to_string(&disk_nb).unwrap();
    let (skinny_nb_str, detached_cnt) =
        crate::notebook::detach_large_outputs(&disk_nb_str, 128 * 1024).unwrap();
    assert_eq!(detached_cnt, 1);
    let skinny_val: Value = serde_json::from_str(&skinny_nb_str).unwrap();
    let ref_obj = skinny_val["cells"][0]["outputs"][0]["data"]["image/png"].clone();
    let mut bomb_cells = Vec::new();
    for i in 0..8 {
        bomb_cells.push(json!({
            "id": format!("c{i}"),
            "cell_type": "code",
            "execution_count": i + 1,
            "metadata": {},
            "source": ["x\n"],
            "outputs": [{
                "output_type": "display_data",
                "metadata": {},
                "data": { "image/png": ref_obj.clone() }
            }]
        }));
    }
    let bomb_str = serde_json::to_string(&json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": bomb_cells
    }))
    .unwrap();
    let bomb_err =
        crate::notebook::rehydrate_outputs_from_disk(&bomb_str, Some(&disk_nb_str)).unwrap_err();
    assert_eq!(
        bomb_err.downcast_ref::<yi_proto::AppError>().unwrap().key(),
        Some("notes.notebookTooLarge")
    );

    // ri-14: notebook secret check covers SVG, Plotly/Vega JSON, JS outputs, and cell.attachments
    let sec_nb = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [
            {
                "id": "m0",
                "cell_type": "markdown",
                "metadata": {},
                "source": ["hello"],
                "attachments": {
                    "leak.svg": { "image/svg+xml": "<svg>ghp_111111111122222222223333333333444444</svg>" }
                }
            },
            {
                "id": "c1",
                "cell_type": "code",
                "execution_count": 1,
                "metadata": {},
                "source": ["plot()"],
                "outputs": [
                    {
                        "output_type": "display_data",
                        "metadata": {},
                        "data": {
                            "application/vnd.plotly.v1+json": { "layout": { "title": "sk-proj-abcdefghijklmnopqrstuvwxyz1234567890" } },
                            "image/png": base64::engine::general_purpose::STANDARD.encode(b"not-scanned-raster")
                        }
                    }
                ]
            }
        ]
    });
    let scan_text = crate::notebook::collect_text_for_secret_check(&sec_nb);
    assert!(scan_text.contains("ghp_111111111122222222223333333333444444"));
    assert!(scan_text.contains("sk-proj-abcdefghijklmnopqrstuvwxyz1234567890"));

    // ri-36: update_cell ignores outputs on non-code cells and strips attachments when converting to code
    let md_nb = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [{
            "id": "m0",
            "cell_type": "markdown",
            "metadata": {},
            "source": ["# Hi"],
            "attachments": { "a.png": { "image/png": "AAAA" } }
        }]
    });
    let after_md_upd = crate::notebook::apply_notebook_cell_ops(
        &serde_json::to_string(&md_nb).unwrap(),
        &json!({
            "op": "update_cell",
            "cellIndex": 0,
            "source": "# Still MD",
            "outputs": [{ "output_type": "stream", "name": "stdout", "text": "bad" }],
            "execution_count": 5
        }),
    )
    .unwrap();
    let after_md_val: Value = serde_json::from_str(&after_md_upd).unwrap();
    assert!(after_md_val["cells"][0].get("outputs").is_none());
    assert!(after_md_val["cells"][0].get("execution_count").is_none());

    let after_to_code = crate::notebook::apply_notebook_cell_ops(
        &after_md_upd,
        &json!({ "op": "update_cell", "cellIndex": 0, "cellType": "code" }),
    )
    .unwrap();
    let after_code_val: Value = serde_json::from_str(&after_to_code).unwrap();
    assert!(after_code_val["cells"][0].get("attachments").is_none());

    // ri-15 + ri-16 + ri-36: HTML self-closing <svg />, outline line numbers, safe meta injection, and trash folder
    let html_with_svg = "<!doctype html>\n<html>\n<head>\n<style>\nbody {\n  color: red;\n}\n</style>\n</head>\n<body>\n<svg class=\"icon\" />\n<h1>Exact Line Twelve</h1>\n</body>\n</html>\n";
    let indexed_html = crate::html::index_html_from_raw_with_times(
        "default",
        ".trash/Reports/Demo.html",
        html_with_svg,
        html_with_svg.len() as u64,
        1,
        1,
        true,
    );
    assert_eq!(indexed_html.meta.folder, "Reports", "trashed HTML folder must strip .trash/ prefix");
    assert_eq!(indexed_html.outline.len(), 1, "self-closing <svg /> must not truncate following headings");
    assert_eq!(indexed_html.outline[0].text, "Exact Line Twelve");
    assert_eq!(indexed_html.outline[0].line, 12, "outline line number must remain exact after multi-line <style>");

    let script_frag = "<div>App</div>\n<script>const tpl = \"<html><head></head></html>\";</script>";
    let injected_frag = crate::html::inject_artifact_meta(script_frag, "App", Some("widget"));
    assert!(
        injected_frag.contains("const tpl = \"<html><head></head></html>\";"),
        "inject_artifact_meta must never inject inside <script> string literals"
    );
    let comment_doc = "<!-- <head> fake -->\n<!doctype html>\n<html data-x=\">\">\n<head data-y=\"a>b\">\n</head>\n<body>Hi</body>\n</html>";
    let injected_comment = crate::html::inject_artifact_meta(comment_doc, "Real", Some("dashboard"));
    assert!(injected_comment.starts_with("<!-- <head> fake -->\n<!doctype html>\n<html data-x=\">\">\n<head data-y=\"a>b\">\n  <meta name=\"yi-artifact\""));

    // ri-17: rewrite_wikilinks respects explicit extensions and vault resolves .htm
    let md_links = "See [[Report]] and [[Report.ipynb]] and [[Report.md]] and [[Dash.html]].\n";
    let rewritten_md = crate::markdown::rewrite_wikilinks(md_links, "Report.md", "Summary.md").unwrap();
    assert!(rewritten_md.contains("[[Summary]]"));
    assert!(rewritten_md.contains("[[Summary.md]]"));
    assert!(rewritten_md.contains("[[Report.ipynb]]"), "renaming .md must NOT rewrite explicit .ipynb link");
    assert!(rewritten_md.contains("[[Dash.html]]"));

    let rewritten_html = crate::markdown::rewrite_wikilinks(md_links, "Dash.html", "Overview.html").unwrap();
    assert!(rewritten_html.contains("[[Overview.html]]"), "renaming .html must preserve explicit .html extension");

    std::fs::write(root.join("LegacyPage.htm"), "<!doctype html><html><body><h1>Legacy</h1></body></html>").unwrap();
    let idx = crate::vault::VaultIndex::scan(&crate::types::VaultConfig {
        id: "default".into(),
        name: "Default".into(),
        root_path: root.display().to_string(),
        attachment_folder: "assets".into(),
        daily_folder: "Daily".into(),
        daily_format: "%Y-%m-%d".into(),
        is_default: true,
        is_obsidian: false,
        available: true,
        created_at: 0,
    })
    .unwrap();
    assert_eq!(idx.resolve_wikilink("LegacyPage").as_deref(), Some("LegacyPage.htm"));
}

#[test]
fn trim_notebook_history_sql_retains_newest_n_and_preserves_unrelated_rows() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("notes-trim.db");
    let store = crate::store::Store::open(&db_path).unwrap();

    let make_entry = |undo_id: &str, vault_id: &str, kind: &str, rel_path: &str, before_raw: Option<&str>, created_at: i64| {
        crate::types::HistoryEntry {
            undo_id: undo_id.into(),
            vault_id: vault_id.into(),
            kind: kind.into(),
            rel_path: rel_path.into(),
            from_path: if kind == "delete" {
                Some(format!(".trash/{rel_path}"))
            } else {
                None
            },
            before_raw: before_raw.map(str::to_string),
            after_raw: Some(format!("{{\"id\":\"{undo_id}\"}}")),
            asset_rel_path: None,
            before_asset_base64: None,
            after_asset_base64: None,
            actor: "user".into(),
            created_at,
        }
    };

    // Oldest `create` snapshot + 25 `overwrite` snapshots (including equal-timestamp ties)
    store
        .push_history(&make_entry("u-create", "default", "create", "Nb.ipynb", None, 1000))
        .unwrap();
    for i in 1..=25 {
        // Group consecutive pairs on the same timestamp to verify deterministic rowid tie-breaking
        let ts = 1000 + ((i + 1) / 2) as i64;
        store
            .push_history(&make_entry(
                &format!("u-{i:02}"),
                "default",
                "overwrite",
                "Nb.ipynb",
                Some(&format!("before-{i}")),
                ts,
            ))
            .unwrap();
    }
    // Preserve delete tombstone, other notebooks in same vault, and same path in another vault
    store
        .push_history(&make_entry("u-del", "default", "delete", "Nb.ipynb", None, 900))
        .unwrap();
    store
        .push_history(&make_entry("u-other", "default", "overwrite", "Other.ipynb", Some("other"), 950))
        .unwrap();
    store
        .push_history(&make_entry("u-v2", "v2", "overwrite", "Nb.ipynb", Some("v2"), 950))
        .unwrap();

    let deleted = store
        .trim_history_for_note("default", "Nb.ipynb", crate::notebook::MAX_NOTEBOOK_HISTORY_PER_FILE)
        .unwrap();
    assert_eq!(deleted, 6, "oldest create + 5 oldest overwrite rows must be deleted");

    // Verify exact newest 20 snapshots remain (u-06..=u-25) and u-create + u-01..=u-05 are gone
    assert!(store.get_history("u-create").unwrap().is_none());
    for i in 1..=5 {
        assert!(
            store.get_history(&format!("u-{i:02}")).unwrap().is_none(),
            "old snapshot u-{i:02} should be pruned"
        );
    }
    for i in 6..=25 {
        assert!(
            store.get_history(&format!("u-{i:02}")).unwrap().is_some(),
            "recent snapshot u-{i:02} must be retained"
        );
    }
    let listed = store.list_history_for_note("default", "Nb.ipynb", 50).unwrap();
    assert_eq!(listed.len(), crate::notebook::MAX_NOTEBOOK_HISTORY_PER_FILE);
    assert_eq!(listed.first().unwrap().undo_id, "u-25");

    // Unrelated rows and delete tombstone remain intact
    assert!(store.get_history("u-del").unwrap().is_some());
    assert!(store.get_history("u-other").unwrap().is_some());
    assert!(store.get_history("u-v2").unwrap().is_some());
}

#[test]
fn vault_index_incremental_scan_reuses_untouched_ipynb_and_reparses_on_change() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let vault = crate::types::VaultConfig {
        id: "default".into(),
        name: "Default".into(),
        root_path: root.display().to_string(),
        attachment_folder: "attachments".into(),
        daily_folder: "Daily".into(),
        daily_format: "YYYY-MM-DD".into(),
        is_default: true,
        is_obsidian: false,
        available: true,
        created_at: 0,
    };

    let nb_v1 = crate::notebook::build_notebook_json(
        &[
            json!({ "cellType": "markdown", "source": "# Initial Analysis\n\nBaseline summary." }),
            json!({ "cellType": "code", "source": "x = 1\n" }),
        ],
        Some("python"),
        None,
    )
    .unwrap();
    std::fs::write(root.join("Note.md"), "# Note v1\n\nSee [[Analysis]].\n").unwrap();
    std::fs::write(root.join("Analysis.ipynb"), &nb_v1).unwrap();

    let mut idx1 = VaultIndex::scan(&vault).unwrap();
    assert_eq!(idx1.notes["Analysis.ipynb"].meta.title, "Initial Analysis");
    assert_eq!(idx1.notes["Analysis.ipynb"].meta.cell_count, Some(2));
    assert_eq!(idx1.backlinks["Analysis.ipynb"].len(), 1);

    // Inject an in-memory sentinel on the cached notebook without altering its (len, mtime_ms)
    idx1.notes
        .get_mut("Analysis.ipynb")
        .unwrap()
        .meta
        .excerpt = "__CACHED_IPYNB_SENTINEL__".into();

    // Modify ONLY Note.md (different length) and run incremental scan
    std::fs::write(
        root.join("Note.md"),
        "# Note v2\n\nUpdated markdown content linking [[Analysis]] again.\n",
    )
    .unwrap();
    let idx2 = VaultIndex::scan_incremental(&vault, Some(&idx1), &[]).unwrap();
    assert!(
        idx2.notes["Note.md"].body_lower.contains("updated markdown content"),
        "modified markdown file must be re-parsed"
    );
    assert_eq!(
        idx2.notes["Analysis.ipynb"].meta.excerpt, "__CACHED_IPYNB_SENTINEL__",
        "untouched .ipynb file with matching (len, mtime_ms) must reuse cached IndexedNote"
    );
    assert_eq!(idx2.backlinks["Analysis.ipynb"].len(), 1);
    assert_eq!(idx2.backlinks["Analysis.ipynb"][0].source_path, "Note.md");

    // force_reparse bypasses the cache even when (len, mtime_ms) is unchanged
    let idx_forced = VaultIndex::scan_incremental(&vault, Some(&idx2), &["Analysis.ipynb"]).unwrap();
    assert_ne!(
        idx_forced.notes["Analysis.ipynb"].meta.excerpt, "__CACHED_IPYNB_SENTINEL__",
        "force_reparse must re-read and re-parse the specified file"
    );

    // Modifying Analysis.ipynb (new size/content) invalidates the cache automatically
    let nb_v2 = crate::notebook::build_notebook_json(
        &[
            json!({ "cellType": "markdown", "source": "# Updated Analysis\n\nRefreshed findings with more details." }),
            json!({ "cellType": "code", "source": "x = 2\n" }),
            json!({ "cellType": "code", "source": "y = x * 10\n" }),
        ],
        Some("python"),
        None,
    )
    .unwrap();
    std::fs::write(root.join("Analysis.ipynb"), &nb_v2).unwrap();
    let idx3 = VaultIndex::scan_incremental(&vault, Some(&idx2), &[]).unwrap();
    assert_ne!(idx3.notes["Analysis.ipynb"].meta.excerpt, "__CACHED_IPYNB_SENTINEL__");
    assert_eq!(idx3.notes["Analysis.ipynb"].meta.title, "Updated Analysis");
    assert_eq!(idx3.notes["Analysis.ipynb"].meta.cell_count, Some(3));

    // Removing Note.md drops it from notes and clears stale backlinks
    std::fs::remove_file(root.join("Note.md")).unwrap();
    let idx4 = VaultIndex::scan_incremental(&vault, Some(&idx3), &[]).unwrap();
    assert!(!idx4.notes.contains_key("Note.md"));
    assert!(idx4.backlinks.get("Analysis.ipynb").is_none());
}

#[test]
fn vault_index_wikilink_o1_maps_match_exact_priority_rules() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let vault = crate::types::VaultConfig {
        id: "default".into(),
        name: "Default".into(),
        root_path: root.display().to_string(),
        attachment_folder: "attachments".into(),
        daily_folder: "Daily".into(),
        daily_format: "YYYY-MM-DD".into(),
        is_default: true,
        is_obsidian: false,
        available: true,
        created_at: 0,
    };

    let nb_json = crate::notebook::build_notebook_json(
        &[json!({ "cellType": "code", "source": "pass" })],
        Some("python"),
        None,
    )
    .unwrap();

    for sub in ["Sub", "Deep/Sub", "a", "b/c", "zz", "Docs", "long-prefix/Specs", "s/Specs"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    // Stage 1: extension priority (.md > .ipynb > .html > .htm) and exact path priority
    std::fs::write(root.join("Dup.md"), "# Dup\n").unwrap();
    std::fs::write(root.join("Dup.ipynb"), &nb_json).unwrap();
    std::fs::write(root.join("Dup.html"), "<!doctype html><html><title>Dup</title><body>hi</body></html>").unwrap();
    std::fs::write(root.join("Legacy.htm"), "<!doctype html><html><title>Legacy</title><body>hi</body></html>").unwrap();
    std::fs::write(root.join("Sub/Target.md"), "# Target\n").unwrap();
    std::fs::write(root.join("Deep/Sub/Target.md"), "# Target\n").unwrap();
    // Stage 2: basename/title match preferring (depth, len, path) and custom frontmatter title
    std::fs::write(root.join("a/Shared.md"), "# Shared\n").unwrap();
    std::fs::write(root.join("b/c/Shared.md"), "# Shared\n").unwrap();
    std::fs::write(root.join("zz/Shared.md"), "# Shared\n").unwrap();
    std::fs::write(
        root.join("Docs/internal-id.md"),
        "---\ntitle: Custom Spec\n---\nBody text.\n",
    )
    .unwrap();
    // Stage 3: suffix match preferring shortest (len, path) and extension priority
    std::fs::write(root.join("long-prefix/Specs/Auth.md"), "# Long Auth\n").unwrap();
    std::fs::write(root.join("s/Specs/Auth.md"), "# Short Auth\n").unwrap();
    std::fs::write(root.join("s/Specs/Auth.ipynb"), &nb_json).unwrap();

    let idx = VaultIndex::scan(&vault).unwrap();

    // Build an unindexed copy (lookup_ready = false) to assert 100% parity with linear fallback
    let mut unindexed = VaultIndex::default();
    unindexed.notes = idx.notes.clone();

    let cases: &[(&str, Option<&str>)] = &[
        ("Dup", Some("Dup.md")),
        ("Dup.ipynb", Some("Dup.ipynb")),
        ("dup.ipynb", Some("Dup.ipynb")),
        ("Dup.html", Some("Dup.html")),
        ("Legacy", Some("Legacy.htm")),
        ("Sub/Target", Some("Sub/Target.md")),
        ("sub/target", Some("Sub/Target.md")),
        ("Shared", Some("a/Shared.md")),
        ("Custom Spec", Some("Docs/internal-id.md")),
        ("custom spec", Some("Docs/internal-id.md")),
        ("internal-id", Some("Docs/internal-id.md")),
        ("Specs/Auth", Some("s/Specs/Auth.md")),
        ("Specs/Auth.ipynb", Some("s/Specs/Auth.ipynb")),
        ("   ", None),
        ("DoesNotExist", None),
    ];

    for &(target, expected) in cases {
        let got_fast = idx.resolve_wikilink(target);
        let got_fallback = unindexed.resolve_wikilink(target);
        assert_eq!(
            got_fast.as_deref(),
            expected,
            "O(1) resolve_wikilink({target:?}) mismatch"
        );
        assert_eq!(
            got_fast, got_fallback,
            "O(1) map must match fallback scan exactly for {target:?}"
        );
    }
}

#[test]
fn vault_index_incremental_scan_respects_nanosecond_mtime_and_canon_root() {
    use std::time::{Duration, UNIX_EPOCH};

    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let root_a = dir_a.path();
    let root_b = dir_b.path();

    let make_vault = |root: &std::path::Path| crate::types::VaultConfig {
        id: "default".into(),
        name: "Default".into(),
        root_path: root.display().to_string(),
        attachment_folder: "attachments".into(),
        daily_folder: "Daily".into(),
        daily_format: "YYYY-MM-DD".into(),
        is_default: true,
        is_obsidian: false,
        available: true,
        created_at: 0,
    };

    let vault_a = make_vault(root_a);
    let vault_b = make_vault(root_b);
    let t1 = UNIX_EPOCH + Duration::new(1_700_000_000, 100_000);
    let t2 = UNIX_EPOCH + Duration::new(1_700_000_000, 600_000);

    // 1. Nanosecond mtime sensitivity within the exact same millisecond and byte length
    let file_a = root_a.join("SubMs.md");
    std::fs::write(&file_a, "# SameLen A\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file_a)
        .unwrap()
        .set_modified(t1)
        .unwrap();
    let md1 = std::fs::metadata(&file_a).unwrap();

    let mut idx1 = VaultIndex::scan(&vault_a).unwrap();
    assert_eq!(
        idx1.canon_root.as_deref(),
        Some(std::fs::canonicalize(root_a).unwrap().as_path())
    );
    idx1.notes.get_mut("SubMs.md").unwrap().meta.excerpt = "__SUBMS_SENTINEL__".into();

    // Direct sub-millisecond fingerprint mismatch check (even on filesystems with coarse mtime)
    let mut idx_ns_shifted = VaultIndex::scan(&vault_a).unwrap();
    idx_ns_shifted
        .notes
        .get_mut("SubMs.md")
        .unwrap()
        .meta
        .excerpt = "__NS_SHIFT_SENTINEL__".into();
    let (orig_len, orig_ns) = idx_ns_shifted.fingerprint["SubMs.md"];
    idx_ns_shifted
        .fingerprint
        .insert("SubMs.md".into(), (orig_len, orig_ns - 500));
    let idx_ns_reparsed =
        VaultIndex::scan_incremental(&vault_a, Some(&idx_ns_shifted), &[]).unwrap();
    assert_ne!(
        idx_ns_reparsed.notes["SubMs.md"].meta.excerpt,
        "__NS_SHIFT_SENTINEL__",
        "a 500ns mtime difference within the same millisecond must invalidate the cache"
    );

    // Real filesystem sub-millisecond mtime change with identical length and same millisecond
    std::fs::write(&file_a, "# SameLen B\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file_a)
        .unwrap()
        .set_modified(t2)
        .unwrap();
    let md2 = std::fs::metadata(&file_a).unwrap();
    if crate::vault::meta_mtime_ns(&md2) != crate::vault::meta_mtime_ns(&md1) {
        assert_ne!(VaultIndex::disk_fingerprint(&vault_a), idx1.fingerprint);
        let idx2 = VaultIndex::scan_incremental(&vault_a, Some(&idx1), &[]).unwrap();
        assert_ne!(idx2.notes["SubMs.md"].meta.excerpt, "__SUBMS_SENTINEL__");
        assert!(idx2.notes["SubMs.md"].body_lower.contains("samelen b"));
    }

    // 2. canon_root mismatch guard: same vault_id, rel_path, byte length, and exact mtime_ns on another root
    let shared_a = root_a.join("Shared.md");
    let shared_b = root_b.join("Shared.md");
    std::fs::write(&shared_a, "# From Vault A\n").unwrap();
    std::fs::write(&shared_b, "# From Vault B\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&shared_a)
        .unwrap()
        .set_modified(t1)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&shared_b)
        .unwrap()
        .set_modified(t1)
        .unwrap();

    let idx_a = VaultIndex::scan(&vault_a).unwrap();
    let idx_b = VaultIndex::scan_incremental(&vault_b, Some(&idx_a), &[]).unwrap();
    assert_eq!(
        idx_b.canon_root.as_deref(),
        Some(std::fs::canonicalize(root_b).unwrap().as_path())
    );
    assert!(
        idx_b.notes["Shared.md"].body_lower.contains("from vault b"),
        "cache from a different canonical vault root must never be reused"
    );
}

#[tokio::test]
async fn notes_list_refresh_true_performs_full_rescan_bypassing_cache() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    notes
        .engine
        .command(
            "notes.create",
            json!({ "title": "Doc", "body": "# Fresh Heading\n\nReal body content.\n" }),
        )
        .await
        .unwrap();

    let vault = notes.engine.resolve_vault(None).unwrap();
    let mut poisoned = VaultIndex::scan(&vault).unwrap();
    poisoned.notes.get_mut("Doc.md").unwrap().meta.excerpt = "__STALE_CACHE_SENTINEL__".into();
    notes
        .engine
        .indexes
        .write()
        .unwrap()
        .insert(vault.id.clone(), Arc::new(poisoned));

    // Incremental refresh reuses cached entry while disk (canon_root, len, mtime_ns) is unchanged
    notes.engine.refresh_vault(&vault).unwrap();
    let cached_list = notes.engine.command("notes.list", json!({})).await.unwrap();
    let cached_doc = cached_list["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"] == "Doc.md")
        .unwrap();
    assert_eq!(cached_doc["excerpt"], "__STALE_CACHE_SENTINEL__");

    // Explicit `notes.list { refresh: true }` forces a full rescan and recovers fresh disk metadata
    let refreshed_list = notes
        .engine
        .command("notes.list", json!({ "refresh": true }))
        .await
        .unwrap();
    let refreshed_doc = refreshed_list["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"] == "Doc.md")
        .unwrap();
    assert_ne!(refreshed_doc["excerpt"], "__STALE_CACHE_SENTINEL__");
    assert!(refreshed_doc["excerpt"]
        .as_str()
        .unwrap()
        .contains("Real body content"));
}

#[test]
fn vault_watch_coordinator_skips_unchanged_and_detects_create_rename_delete() {
    use crate::vault::{VaultPollOutcome, VaultWatchCoordinator, VaultWatchDecision};

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("Sub")).unwrap();
    std::fs::write(root.join("Alpha.md"), "# Alpha\n\nInitial body.\n").unwrap();
    std::fs::write(
        root.join("Sub/Init.ipynb"),
        r#"{"cells":[],"metadata":{},"nbformat":4,"nbformat_minor":5}"#,
    )
    .unwrap();

    let vault = crate::types::VaultConfig {
        id: "v-watch-1".into(),
        name: "WatchVault".into(),
        root_path: root.display().to_string(),
        attachment_folder: "attachments".into(),
        daily_folder: "Daily".into(),
        daily_format: "YYYY-MM-DD".into(),
        is_default: true,
        is_obsidian: false,
        available: true,
        created_at: 0,
    };

    let mut idx = VaultIndex::scan(&vault).unwrap();
    let coord = VaultWatchCoordinator::new(200, 30_000);
    let t0 = 1_700_000_000_000i64;
    coord.seed_vault(&vault, t0);

    // 1. Unchanged vault before fallback interval: 0 full scans, pure dir-only probe skips
    for offset in [2_000i64, 4_000, 6_000] {
        let (outcome, fresh) = coord.poll_vault(&vault, Some(&idx), t0 + offset).unwrap();
        assert_eq!(
            outcome,
            VaultPollOutcome::Unchanged {
                decision: VaultWatchDecision::Unchanged,
                did_full_scan: false,
            }
        );
        assert!(fresh.is_none());
    }
    let stats_idle = coord.stats(&vault.id);
    assert_eq!(stats_idle.dir_probes, 3);
    assert_eq!(stats_idle.unchanged_skips, 3);
    assert_eq!(stats_idle.dir_change_scans, 0);
    assert_eq!(stats_idle.full_reconciles, 0);
    assert_eq!(stats_idle.delta_refreshes, 0);

    // 2. Creating a new .md file is detected immediately via directory fingerprint change
    std::fs::write(root.join("Created.md"), "# Created\n\nHello.\n").unwrap();
    let (outcome, fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 8_000).unwrap();
    assert_eq!(
        outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::DirFingerprintChanged,
            did_full_scan: true,
        }
    );
    idx = fresh.expect("fresh index after create");
    assert!(idx.notes.contains_key("Created.md"));

    // Next poll with no further disk edits returns Unchanged again
    let (outcome, fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 10_000).unwrap();
    assert_eq!(
        outcome,
        VaultPollOutcome::Unchanged {
            decision: VaultWatchDecision::Unchanged,
            did_full_scan: false,
        }
    );
    assert!(fresh.is_none());

    // 3. Same-directory rename of .md is detected immediately (even within the same timestamp tick)
    std::fs::rename(root.join("Created.md"), root.join("Renamed.md")).unwrap();
    let (outcome, fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 12_000).unwrap();
    assert_eq!(
        outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::DirFingerprintChanged,
            did_full_scan: true,
        }
    );
    idx = fresh.expect("fresh index after rename");
    assert!(!idx.notes.contains_key("Created.md"));
    assert!(idx.notes.contains_key("Renamed.md"));

    // 4. Creating, renaming, and deleting a nested .ipynb notebook is detected immediately
    std::fs::write(
        root.join("Sub/Added.ipynb"),
        r#"{"cells":[],"metadata":{},"nbformat":4,"nbformat_minor":5}"#,
    )
    .unwrap();
    let (outcome, fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 14_000).unwrap();
    assert_eq!(
        outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::DirFingerprintChanged,
            did_full_scan: true,
        }
    );
    idx = fresh.expect("fresh index after ipynb create");
    assert!(idx.notes.contains_key("Sub/Added.ipynb"));

    std::fs::rename(root.join("Sub/Added.ipynb"), root.join("Sub/Moved.ipynb")).unwrap();
    let (outcome, fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 16_000).unwrap();
    assert_eq!(
        outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::DirFingerprintChanged,
            did_full_scan: true,
        }
    );
    idx = fresh.expect("fresh index after ipynb rename");
    assert!(!idx.notes.contains_key("Sub/Added.ipynb"));
    assert!(idx.notes.contains_key("Sub/Moved.ipynb"));

    std::fs::remove_file(root.join("Sub/Moved.ipynb")).unwrap();
    std::fs::remove_file(root.join("Renamed.md")).unwrap();
    let (outcome, fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 18_000).unwrap();
    assert_eq!(
        outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::DirFingerprintChanged,
            did_full_scan: true,
        }
    );
    idx = fresh.expect("fresh index after delete");
    assert!(!idx.notes.contains_key("Sub/Moved.ipynb"));
    assert!(!idx.notes.contains_key("Renamed.md"));
    assert_eq!(coord.stats(&vault.id).full_reconciles, 0);
}

#[test]
fn vault_watch_coordinator_coalesces_notify_burst_and_catches_inplace_edit_on_fallback() {
    use crate::vault::{
        probe_dir_mtimes, VaultPollOutcome, VaultWatchCoordinator, VaultWatchDecision,
    };

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let alpha_path = root.join("Alpha.md");
    let beta_path = root.join("Beta.md");
    std::fs::write(&alpha_path, "# Alpha\n\ninitial alpha\n").unwrap();
    std::fs::write(&beta_path, "# Beta\n\ninitial beta\n").unwrap();

    let vault = crate::types::VaultConfig {
        id: "v-watch-2".into(),
        name: "FallbackVault".into(),
        root_path: root.display().to_string(),
        attachment_folder: "attachments".into(),
        daily_folder: "Daily".into(),
        daily_format: "YYYY-MM-DD".into(),
        is_default: true,
        is_obsidian: false,
        available: true,
        created_at: 0,
    };

    let mut idx = VaultIndex::scan(&vault).unwrap();
    let coord = VaultWatchCoordinator::new(200, 30_000);
    let t0 = 1_800_000_000_000i64;
    coord.seed_vault(&vault, t0);

    // 1. Burst of notify_change events within the 200ms debounce window coalesces cleanly
    std::fs::write(&alpha_path, "# Alpha\n\nnotified alpha update\n").unwrap();
    std::fs::write(&beta_path, "# Beta\n\nnotified beta update\n").unwrap();
    coord.notify_change_at(&vault.id, Some("Alpha.md".into()), t0 + 1_000);
    coord.notify_change_at(&vault.id, Some("Beta.md".into()), t0 + 1_040);
    coord.notify_change_at(&vault.id, Some("Alpha.md".into()), t0 + 1_080);
    coord.notify_change_at(&vault.id, Some("Alpha.md".into()), t0 + 1_120);

    // Inside debounce window (130ms after last event at t0 + 1120): must defer, 0 scans
    assert!(coord.take_ready_changes(t0 + 1_250).is_empty());
    let (mid_outcome, mid_fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 1_250).unwrap();
    assert_eq!(
        mid_outcome,
        VaultPollOutcome::Unchanged {
            decision: VaultWatchDecision::Unchanged,
            did_full_scan: false,
        }
    );
    assert!(mid_fresh.is_none());

    // Once debounce window elapses (t0 + 1320 >= t0 + 1120 + 200): single coalesced DeltaRefresh
    let (delta_outcome, delta_fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 1_320).unwrap();
    assert_eq!(
        delta_outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::DeltaRefresh {
                rel_paths: vec!["Alpha.md".into(), "Beta.md".into()],
                vault_wide: false,
                coalesced_count: 4,
            },
            did_full_scan: true,
        }
    );
    idx = delta_fresh.expect("fresh index after coalesced delta refresh");
    assert!(idx.notes["Alpha.md"].body_lower.contains("notified alpha update"));
    assert!(idx.notes["Beta.md"].body_lower.contains("notified beta update"));
    assert_eq!(coord.stats(&vault.id).delta_refreshes, 1);
    assert_eq!(coord.stats(&vault.id).full_reconciles, 0);
    assert_eq!(coord.last_full_reconcile_ms(&vault.id), Some(t0));

    // 2. Same-dir in-place file edit (without bumping parent dir mtime or calling notify_change):
    // skipped before fallback window, then deterministically caught at now_ms >= last_full_reconcile_ms + 30_000
    let dir_fp_before = probe_dir_mtimes(&vault);
    std::fs::write(
        &alpha_path,
        "# Alpha\n\nin-place external edit caught by deterministic 30s fallback reconciliation\n",
    )
    .unwrap();
    // Simulate a filesystem whose parent directory mtime stays frozen on in-place file overwrite
    if probe_dir_mtimes(&vault) != dir_fp_before {
        // Re-baseline dir_fp only if the host OS bumped directory mtime on truncate/write,
        // preserving last_full_reconcile_ms = t0 so we strictly exercise the fallback path.
        coord.seed_vault(&vault, t0);
    }

    // Before fallback deadline (t0 + 29_999 < t0 + 30_000): Unchanged, 0 full scans
    let (pre_outcome, pre_fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 29_999).unwrap();
    assert_eq!(
        pre_outcome,
        VaultPollOutcome::Unchanged {
            decision: VaultWatchDecision::Unchanged,
            did_full_scan: false,
        }
    );
    assert!(pre_fresh.is_none());
    assert_eq!(coord.stats(&vault.id).full_reconciles, 0);

    // At fallback deadline (t0 + 30_000 >= t0 + 30_000): triggers FallbackFullReconcile and catches edit
    let (fb_outcome, fb_fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 30_000).unwrap();
    assert_eq!(
        fb_outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::FallbackFullReconcile,
            did_full_scan: true,
        }
    );
    idx = fb_fresh.expect("fresh index after fallback full reconciliation");
    assert!(idx.notes["Alpha.md"]
        .body_lower
        .contains("deterministic 30s fallback reconciliation"));
    assert_eq!(coord.stats(&vault.id).full_reconciles, 1);
    assert_eq!(coord.last_full_reconcile_ms(&vault.id), Some(t0 + 30_000));

    // Subsequent poll before next 30s window skips cleanly again
    let (post_outcome, post_fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 32_000).unwrap();
    assert_eq!(
        post_outcome,
        VaultPollOutcome::Unchanged {
            decision: VaultWatchDecision::Unchanged,
            did_full_scan: false,
        }
    );
    assert!(post_fresh.is_none());
}

#[tokio::test]
async fn vault_watch_coordinator_async_channel_coalesces_burst_and_engine_refreshes() {
    use crate::vault::VaultWatchCoordinator;
    use std::collections::BTreeSet;

    // 1. Direct async event channel burst coalescing
    let coord = Arc::new(VaultWatchCoordinator::new(80, 30_000));
    let consumer = coord.clone();
    let handle = tokio::spawn(async move {
        let first = consumer.recv_notification().await;
        assert!(first.is_some());
        consumer.coalesce_burst().await;
        consumer.take_all_pending_changes()
    });
    tokio::task::yield_now().await;

    for path in ["A.md", "B.md", "A.md", "Sub/C.ipynb", "B.md"] {
        coord.notify_change("v-async", Some(path.into()));
    }

    let batches = handle.await.unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].vault_id, "v-async");
    assert_eq!(batches[0].coalesced_count, 5);
    assert!(!batches[0].vault_wide);
    assert_eq!(
        batches[0].rel_paths,
        BTreeSet::from(["A.md".into(), "B.md".into(), "Sub/C.ipynb".into()])
    );

    // 2. End-to-end Engine::notify_vault_change triggers immediate debounced index refresh
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();
    let vault = notes.engine.resolve_vault(None).unwrap();
    let ext_path = std::path::Path::new(&vault.root_path).join("Hooked.md");
    std::fs::write(&ext_path, "# Hooked\n\nUpdated via external hook.\n").unwrap();

    notes
        .engine
        .notify_vault_change(&vault.id, Some("Hooked.md".into()));

    let mut found = false;
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let listed = notes.engine.command("notes.list", json!({})).await.unwrap();
        if listed["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["path"] == "Hooked.md")
        {
            found = true;
            break;
        }
    }
    assert!(
        found,
        "Engine::notify_vault_change should refresh external note within debounce window"
    );
}

#[test]
fn vault_watch_coordinator_ignores_hidden_dir_churn_clock_skew_mixed_burst_and_symlinks() {
    use crate::vault::{
        probe_dir_mtimes, VaultPollOutcome, VaultWatchCoordinator, VaultWatchDecision,
    };

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("Sub")).unwrap();
    for ignored in [".git", ".obsidian", ".yi-notes", "node_modules"] {
        std::fs::create_dir_all(root.join(ignored)).unwrap();
    }
    let alpha_path = root.join("Alpha.md");
    std::fs::write(&alpha_path, "# Alpha\n\nReal alpha content.\n").unwrap();
    std::fs::write(root.join("Sub/Nested.md"), "# Nested\n\nBody.\n").unwrap();

    let vault = crate::types::VaultConfig {
        id: "v-watch-edge".into(),
        name: "EdgeVault".into(),
        root_path: root.display().to_string(),
        attachment_folder: "attachments".into(),
        daily_folder: "Daily".into(),
        daily_format: "YYYY-MM-DD".into(),
        is_default: true,
        is_obsidian: true,
        available: true,
        created_at: 0,
    };

    let mut idx = VaultIndex::scan(&vault).unwrap();
    let coord = VaultWatchCoordinator::new(200, 30_000);
    let t0 = 1_900_000_000_000i64;
    coord.seed_vault(&vault, t0);

    // 1. Churn inside hidden/ignored directories (.git, .obsidian, .yi-notes, node_modules)
    // must NOT alter `probe_dir_mtimes` or trigger scans.
    let fp_before_churn = probe_dir_mtimes(&vault);
    for ignored in [".git", ".obsidian", ".yi-notes", "node_modules"] {
        let f = root.join(ignored).join("churn.tmp");
        std::fs::write(&f, "internal churn").unwrap();
        std::fs::write(&f, "more churn").unwrap();
        std::fs::remove_file(&f).unwrap();
    }
    assert_eq!(probe_dir_mtimes(&vault), fp_before_churn);
    let (churn_outcome, churn_fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 2_000).unwrap();
    assert_eq!(
        churn_outcome,
        VaultPollOutcome::Unchanged {
            decision: VaultWatchDecision::Unchanged,
            did_full_scan: false,
        }
    );
    assert!(churn_fresh.is_none());

    // 2. Mixed burst (specific `rel_path` + `vault_wide: None`) still preserves `rel_paths`
    // in `force_refs`, so a poisoned/same-mtime entry for `Alpha.md` is force-reparsed!
    idx.notes.get_mut("Alpha.md").unwrap().meta.excerpt = "__MIXED_BURST_STALE__".into();
    idx.notes.get_mut("Alpha.md").unwrap().meta.etag = "0:stale".into();
    coord.notify_change_at(&vault.id, Some("Alpha.md".into()), t0 + 3_000);
    coord.notify_change_at(&vault.id, None, t0 + 3_050);
    let (mixed_outcome, mixed_fresh) = coord.poll_vault(&vault, Some(&idx), t0 + 3_300).unwrap();
    assert_eq!(
        mixed_outcome,
        VaultPollOutcome::Changed {
            decision: VaultWatchDecision::DeltaRefresh {
                rel_paths: vec!["Alpha.md".into()],
                vault_wide: true,
                coalesced_count: 2,
            },
            did_full_scan: true,
        }
    );
    idx = mixed_fresh.expect("mixed vault-wide burst should force-reparse notified rel_paths");
    assert_ne!(idx.notes["Alpha.md"].meta.excerpt, "__MIXED_BURST_STALE__");
    assert_eq!(coord.last_full_reconcile_ms(&vault.id), Some(t0 + 3_300));

    // 3. Backward wall-clock skew (`now_ms < last_full_reconcile_ms` and `now_ms < first_event_ms`)
    // must immediately trigger reconciliation / readiness instead of stalling.
    let (skew_outcome, _) = coord.poll_vault(&vault, Some(&idx), t0 + 1_000).unwrap();
    assert_eq!(
        skew_outcome,
        VaultPollOutcome::Unchanged {
            decision: VaultWatchDecision::FallbackFullReconcile,
            did_full_scan: true,
        }
    );
    assert_eq!(coord.last_full_reconcile_ms(&vault.id), Some(t0 + 1_000));

    coord.notify_change_at(&vault.id, Some("Alpha.md".into()), t0 + 5_000);
    let ready_on_skew = coord.take_ready_changes(t0 + 4_000);
    assert_eq!(ready_on_skew.len(), 1);
    assert_eq!(ready_on_skew[0].vault_id, vault.id);

    // 4. Symlinked `.trash`, outside symlinks, and cyclic directory symlinks must never escape or loop.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("Secret.md"), "# Secret\n").unwrap();
        symlink(outside.path(), root.join(".trash")).unwrap();
        symlink(outside.path(), root.join("EscapeDir")).unwrap();
        symlink(root, root.join("Sub/LoopRoot")).unwrap();

        let fp = probe_dir_mtimes(&vault);
        assert!(
            !fp.dirs.contains_key(".trash"),
            "symlinked .trash must not be traversed by probe_dir_mtimes"
        );
        assert!(
            !fp.dirs.contains_key("EscapeDir"),
            "outside symlink directory must not be traversed"
        );
        assert!(
            !fp.dirs.contains_key("Sub/LoopRoot"),
            "cyclic symlink directory must not be traversed"
        );
    }
}

#[tokio::test]
async fn vault_watch_engine_sustained_notify_burst_does_not_starve_periodic_probe() {
    use crate::vault::VaultWatchCoordinator;
    use std::sync::atomic::{AtomicBool, Ordering};

    // 1. Continuous burst hitting `max_deadline` in `coalesce_burst` flushes promptly and drains channel
    let coord = Arc::new(VaultWatchCoordinator::new(25, 30_000));
    let stop_spam = Arc::new(AtomicBool::new(false));
    let spam_coord = coord.clone();
    let spam_stop = stop_spam.clone();
    let spammer = tokio::spawn(async move {
        while !spam_stop.load(Ordering::Relaxed) {
            spam_coord.notify_change("v-drain", Some("Spam.md".into()));
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });

    let first = coord.recv_notification().await;
    assert!(first.is_some());
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        coord.coalesce_burst(),
    )
    .await
    .expect("coalesce_burst must finish at max_deadline even under sustained notify burst");
    let drained = coord.take_all_pending_changes();
    stop_spam.store(true, Ordering::Relaxed);
    spammer.await.unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].vault_id, "v-drain");
    assert!(drained[0].coalesced_count >= 1);

    // 2. Sustained `notify_vault_change` spam on vault A must NOT starve periodic `poll_external_changes`
    // from detecting a passive external note added to vault B!
    let tmp = TempDir::new().unwrap();
    let passive_dir = tmp.path().join("passive-vault");
    std::fs::create_dir_all(&passive_dir).unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    let passive_vault = notes
        .engine
        .command(
            "notes.vaults.add",
            json!({ "name": "Passive", "rootPath": passive_dir.to_string_lossy() }),
        )
        .await
        .unwrap();
    let passive_vid = passive_vault["id"].as_str().unwrap().to_string();

    // Create a passive note in vault B (never passed to `notify_vault_change`)
    std::fs::write(
        passive_dir.join("PassiveExternal.md"),
        "# Passive\n\nDiscovered despite notify storm on default vault.\n",
    )
    .unwrap();

    // Continuously fire `notify_vault_change` on `"default"` every 50ms
    let stop_engine_spam = Arc::new(AtomicBool::new(false));
    let spam_eng = notes.engine.clone();
    let spam_flag = stop_engine_spam.clone();
    let engine_spammer = tokio::spawn(async move {
        while !spam_flag.load(Ordering::Relaxed) {
            spam_eng.notify_vault_change("default", Some("Welcome.md".into()));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });

    let mut discovered = false;
    for _ in 0..90 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let listed = notes
            .engine
            .command("notes.list", json!({ "vaultId": passive_vid }))
            .await
            .unwrap();
        if listed["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["path"] == "PassiveExternal.md")
        {
            discovered = true;
            break;
        }
    }
    stop_engine_spam.store(true, Ordering::Relaxed);
    engine_spammer.await.unwrap();

    assert!(
        discovered,
        "sustained notify_vault_change burst on one vault must not starve periodic poll_external_changes on other vaults"
    );
    let passive_stats = notes.engine.watch_coordinator().stats(&passive_vid);
    assert!(
        passive_stats.dir_probes >= 1 || passive_stats.dir_change_scans >= 1,
        "periodic probe must execute for passive vault under sustained notify load: {passive_stats:?}"
    );
}

#[test]
fn html_set_title_handles_comments_svg_scripts_missing_head_and_fragments() {
    // 1. Updates real <title> while ignoring comments, <svg><title>, and <script> literals
    let doc = concat!(
        "<!doctype html>\n",
        "<!-- <title>Commented Title</title> -->\n",
        "<html>\n<head>\n",
        "  <svg><title>Icon Tooltip</title></svg>\n",
        "  <title>Old Deck</title>\n",
        "</head>\n<body>\n",
        "  <h1>Hero Banner</h1>\n",
        "  <script>const tpl = '<title>Script Fake</title>';</script>\n",
        "</body>\n</html>\n",
    );
    let updated = crate::html::set_html_title(doc, "Quiet & Speed <v2>", "Quiet - Speed -v2-")
        .expect("should update real <title>");
    assert!(updated.contains("<!-- <title>Commented Title</title> -->"));
    assert!(updated.contains("<svg><title>Icon Tooltip</title></svg>"));
    assert!(updated.contains("<title>Quiet &amp; Speed &lt;v2&gt;</title>"));
    assert!(updated.contains("<h1>Hero Banner</h1>"));
    assert!(updated.contains("const tpl = '<title>Script Fake</title>';"));
    let idx = crate::html::index_html_from_raw_with_times(
        "default",
        "Quiet - Speed -v2-.html",
        &updated,
        updated.len() as u64,
        1000,
        1000,
        false,
    );
    assert_eq!(idx.meta.title, "Quiet & Speed <v2>");
    // Idempotent when already matching
    assert!(crate::html::set_html_title(&updated, "Quiet & Speed <v2>", "Quiet - Speed -v2-").is_none());

    // 2. Empty <title></title> is filled in-place without adding a second <title>
    let empty_t = "<!doctype html><html><head><title></title></head><body><h1>Hero</h1></body></html>";
    let filled = crate::html::set_html_title(empty_t, "Filled", "Filled").unwrap();
    assert_eq!(
        filled,
        "<!doctype html><html><head><title>Filled</title></head><body><h1>Hero</h1></body></html>"
    );

    // 3. Missing <title> inside <head> inserts <title> while leaving <h1> untouched
    let no_title = "<!doctype html><html><head><meta charset=\"utf-8\"></head><body><h1>Keep H1</h1></body></html>";
    let inserted = crate::html::set_html_title(no_title, "Renamed Deck", "Renamed Deck").unwrap();
    assert!(inserted.contains("<title>Renamed Deck</title>"));
    assert!(inserted.contains("<h1>Keep H1</h1>"));

    // 4. Missing <head> under <html> inserts <head><title>...</title></head>
    let no_head = "<!doctype html><html lang=\"en\"><body><h1>Body</h1></body></html>";
    let with_head = crate::html::set_html_title(no_head, "Fresh", "Fresh").unwrap();
    assert!(with_head.contains("<head>\n  <title>Fresh</title>\n</head>"));
    assert!(with_head.contains("<h1>Body</h1>"));

    // 5. Bare fragment without <h1> needs no edit when title matches stem, but prepends <title> if <h1> exists
    let plain_frag = "<section><p>Hello</p></section>";
    assert!(crate::html::set_html_title(plain_frag, "Hello", "Hello").is_none());
    let h1_frag = "<h1>Original Heading</h1><p>Body</p>";
    let patched_frag = crate::html::set_html_title(h1_frag, "Renamed Frag", "Renamed Frag").unwrap();
    assert!(patched_frag.starts_with("<title>Renamed Frag</title>\n"));
    assert!(patched_frag.contains("<h1>Original Heading</h1>"));

    // 6. Quoted HTML inside attributes (<meta content="...">, <iframe srcdoc="...">) must never be matched or mutated
    let attr_doc = concat!(
        "<!doctype html>\n",
        "<html><head>\n",
        "  <meta name=\"description\" content=\"Example <title>Meta Fake</title> and <h1>Meta H1</h1>\">\n",
        "  <title>Real Page Title</title>\n",
        "</head><body>\n",
        "  <iframe srcdoc=\"<html><head><title>Iframe Fake</title></head><body><h1>Iframe H1</h1></body></html>\"></iframe>\n",
        "</body></html>\n",
    );
    let idx_attr = crate::html::index_html_from_raw_with_times(
        "default",
        "Attr.html",
        attr_doc,
        attr_doc.len() as u64,
        1000,
        1000,
        false,
    );
    assert_eq!(idx_attr.meta.title, "Real Page Title");
    let patched_attr = crate::html::set_html_title(attr_doc, "Updated Real Title", "Updated Real Title")
        .expect("should update real <title> instead of meta/iframe attribute");
    assert!(patched_attr.contains("content=\"Example <title>Meta Fake</title> and <h1>Meta H1</h1>\""));
    assert!(patched_attr.contains("<title>Updated Real Title</title>"));
    assert!(patched_attr.contains("srcdoc=\"<html><head><title>Iframe Fake</title></head><body><h1>Iframe H1</h1></body></html>\""));

    // Attribute-only <title> inside <iframe srcdoc> when document has no real <title> must insert into <head>
    let iframe_only = "<!doctype html><html><head><meta charset=\"utf-8\"></head><body><iframe srcdoc=\"<title>Nested</title>\"></iframe><h1>Outer</h1></body></html>";
    let idx_iframe = crate::html::index_html_from_raw_with_times(
        "default",
        "Outer.html",
        iframe_only,
        iframe_only.len() as u64,
        1000,
        1000,
        false,
    );
    assert_eq!(idx_iframe.meta.title, "Outer");
    let patched_iframe = crate::html::set_html_title(iframe_only, "Renamed Outer", "Renamed Outer").unwrap();
    assert!(patched_iframe.contains("<head>\n  <title>Renamed Outer</title><meta charset=\"utf-8\"></head>"));
    assert!(patched_iframe.contains("srcdoc=\"<title>Nested</title>\""));

    // 7. HTML5 documents with <!doctype html> but omitted <html>/<head> must insert <title> AFTER <!doctype> (avoid Quirks Mode)
    let doctype_omitted = "<!doctype html>\n<meta charset=\"utf-8\">\n<h1>No Html Or Head</h1>";
    let patched_dt = crate::html::set_html_title(doctype_omitted, "Standards Mode", "Standards Mode").unwrap();
    assert!(
        patched_dt.starts_with("<!doctype html>\n<title>Standards Mode</title>\n<meta charset=\"utf-8\">"),
        "expected <title> inserted immediately after <!doctype html>, got: {patched_dt}"
    );
    let bom_doctype = "\u{feff}<!-- lead -->\n<!DOCTYPE html>\n<h1>Bom Doc</h1>";
    let patched_bom = crate::html::set_html_title(bom_doctype, "Bom Standards", "Bom Standards").unwrap();
    assert!(
        patched_bom.starts_with("\u{feff}<!-- lead -->\n<!DOCTYPE html>\n<title>Bom Standards</title>\n<h1>Bom Doc</h1>"),
        "expected BOM + comment + DOCTYPE preserved before <title>, got: {patched_bom}"
    );
}

#[tokio::test]
async fn rename_syncs_html_and_notebook_titles_while_preserving_folder_moves() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // 1. HTML artifact with <title> and <h1>: renaming updates <title> and meta.title while preserving <h1>
    let slide_old = "\u{672a}\u{547d}\u{540d} HTML \u{00b7} \u{4ea4}\u{4e92}\u{5f0f}\u{5e7b}\u{706f}\u{7247}";
    let slide_trimmed = "\u{672a}\u{547d}\u{540d} HTML \u{00b7} \u{4ea4}\u{4e92}\u{5f0f}\u{5e7b}\u{706f}";
    let created_html = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "title": slide_old,
                "docKind": "html",
                "html": format!(
                    "<!doctype html><html><head><title>{slide_old}</title></head><body><h1>Visual Hero</h1><svg><title>Icon</title></svg></body></html>"
                )
            }),
        )
        .await
        .unwrap();
    let old_html_path = created_html["note"]["meta"]["path"].as_str().unwrap().to_string();
    assert_eq!(created_html["note"]["meta"]["title"], slide_old);

    let ren_html = notes
        .engine
        .command(
            "notes.rename",
            json!({
                "vaultId": "default",
                "fromPath": old_html_path,
                "toPath": format!("{slide_trimmed}.html"),
                "title": slide_trimmed
            }),
        )
        .await
        .unwrap();
    assert_eq!(ren_html["note"]["meta"]["path"], format!("{slide_trimmed}.html"));
    assert_eq!(ren_html["note"]["meta"]["title"], slide_trimmed);
    let html_raw = ren_html["note"]["raw"].as_str().unwrap();
    assert!(html_raw.contains(&format!("<title>{slide_trimmed}</title>")));
    assert!(html_raw.contains("<h1>Visual Hero</h1>"));
    assert!(html_raw.contains("<svg><title>Icon</title></svg>"));

    // 2. Same-path rename with explicit `title` still repairs a diverged <title> in place
    let diverged_path = "Diverged.html";
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "title": "Diverged",
                "docKind": "html",
                "html": "<!doctype html><html><head><title>Stale Title</title></head><body><h1>Keep</h1></body></html>"
            }),
        )
        .await
        .unwrap();
    let repaired = notes
        .engine
        .command(
            "notes.rename",
            json!({
                "vaultId": "default",
                "fromPath": diverged_path,
                "toPath": diverged_path,
                "title": "Diverged"
            }),
        )
        .await
        .unwrap();
    assert_eq!(repaired["note"]["meta"]["path"], diverged_path);
    assert_eq!(repaired["note"]["meta"]["title"], "Diverged");
    assert!(repaired["note"]["raw"].as_str().unwrap().contains("<title>Diverged</title>"));

    // 3. Moving an HTML file to another folder (same filename stem, no explicit title) preserves custom <title>
    let custom_html = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "title": "Diff Spec",
                "docKind": "html",
                "html": "<!doctype html><html><head><title>Full Display Title</title></head><body><h1>Body</h1></body></html>"
            }),
        )
        .await
        .unwrap();
    let moved_html = notes
        .engine
        .command(
            "notes.rename",
            json!({
                "vaultId": "default",
                "fromPath": custom_html["note"]["meta"]["path"],
                "toPath": "Archive/Diff Spec.html"
            }),
        )
        .await
        .unwrap();
    assert_eq!(moved_html["note"]["meta"]["path"], "Archive/Diff Spec.html");
    assert_eq!(moved_html["note"]["meta"]["title"], "Full Display Title");

    // 4. Notebook with metadata.yi_console.title AND Notebook with only Markdown # H1 both sync cleanly on rename
    let nb_prop = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "title": "Old Book",
                "docKind": "notebook",
                "properties": { "title": "Old Book Title" },
                "cells": [{ "cellType": "code", "source": "print(42)" }]
            }),
        )
        .await
        .unwrap();
    let nb_prop_ren = notes
        .engine
        .command(
            "notes.rename",
            json!({
                "vaultId": "default",
                "fromPath": nb_prop["note"]["meta"]["path"],
                "toPath": "New Book.ipynb",
                "title": "New Book"
            }),
        )
        .await
        .unwrap();
    assert_eq!(nb_prop_ren["note"]["meta"]["path"], "New Book.ipynb");
    assert_eq!(nb_prop_ren["note"]["meta"]["title"], "New Book");
    assert!(nb_prop_ren["note"]["raw"].as_str().unwrap().contains("print(42)"));

    let nb_h1 = notes
        .engine
        .command(
            "notes.create",
            json!({
                "vaultId": "default",
                "title": "Scratch",
                "docKind": "notebook",
                "cells": [{ "cellType": "markdown", "source": "# Original Heading\n\nNotes" }]
            }),
        )
        .await
        .unwrap();
    assert_eq!(nb_h1["note"]["meta"]["title"], "Original Heading");
    let nb_h1_ren = notes
        .engine
        .command(
            "notes.rename",
            json!({
                "vaultId": "default",
                "fromPath": nb_h1["note"]["meta"]["path"],
                "toPath": "Q4 Analysis.ipynb",
                "title": "Q4 Analysis"
            }),
        )
        .await
        .unwrap();
    assert_eq!(nb_h1_ren["note"]["meta"]["path"], "Q4 Analysis.ipynb");
    assert_eq!(nb_h1_ren["note"]["meta"]["title"], "Q4 Analysis");
    assert!(nb_h1_ren["note"]["raw"].as_str().unwrap().contains("# Original Heading"));

    // 5. Folder-only move of notebook preserves metadata.yi_console.title
    let nb_moved = notes
        .engine
        .command(
            "notes.rename",
            json!({
                "vaultId": "default",
                "fromPath": "Q4 Analysis.ipynb",
                "toPath": "Reports/Q4 Analysis.ipynb"
            }),
        )
        .await
        .unwrap();
    assert_eq!(nb_moved["note"]["meta"]["path"], "Reports/Q4 Analysis.ipynb");
    assert_eq!(nb_moved["note"]["meta"]["title"], "Q4 Analysis");
}

#[tokio::test]
async fn phase1_aliases_yaml_links_blocks_mentions_and_md_link_rewrite() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();

    // 1. Create target note with YAML aliases and a block ID
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "folder": "Specs",
                "title": "Notes Engine",
                "body": "# Architecture\n\nCore indexing pipeline paragraph ^fts-core\n\nSecond unindexed paragraph for auto-stamping.\n",
                "properties": {
                    "aliases": ["PKM Core", "Knowledge Engine"],
                    "tags": ["arch"]
                }
            }),
        )
        .await
        .unwrap();

    // 2. Create source note linking via alias, YAML quoted wikilink, block link, and standard MD relative link
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "folder": "Meetings",
                "title": "Q4 Review",
                "body": concat!(
                    "See [[PKM Core#Architecture]] and [[Notes Engine#^fts-core]].\n",
                    "Standard link: [Spec](../Specs/Notes%20Engine.md#Architecture).\n",
                    "Code ref: `crates/notes/src/vault.rs#L498` and [Docs](https://sqlite.org/fts5.html).\n"
                ),
                "properties": {
                    "related": ["[[Notes Engine]]"],
                    "spec_url": "https://example.com/rfc-142"
                }
            }),
        )
        .await
        .unwrap();

    // 3. Create unlinked note mentioning alias "PKM Core" in plain prose
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Weekly Sync",
                "body": "This week we prioritize PKM Core indexing improvements.\n"
            }),
        )
        .await
        .unwrap();

    // Search finds Notes Engine via alias
    let search_res = notes
        .engine
        .command("notes.search", json!({ "query": "PKM Core" }))
        .await
        .unwrap();
    let hits = search_res["hits"].as_array().unwrap();
    assert_eq!(hits[0]["meta"]["path"], "Specs/Notes Engine.md");
    assert_eq!(hits[0]["meta"]["aliases"], json!(["PKM Core", "Knowledge Engine"]));

    // notes.get with includeUnlinkedMentions=false skips expensive scan while returning backlinks & blocks
    let fast_det = notes
        .engine
        .command(
            "notes.get",
            json!({ "path": "Specs/Notes Engine.md", "includeUnlinkedMentions": false }),
        )
        .await
        .unwrap();
    assert_eq!(fast_det["unlinkedMentions"].as_array().unwrap().len(), 0);
    assert_eq!(fast_det["blocks"].as_array().unwrap().len(), 1);
    assert_eq!(fast_det["blocks"][0]["id"], "fts-core");
    let bls = fast_det["backlinks"].as_array().unwrap();
    assert!(bls.iter().any(|b| b["inFrontmatter"] == true));
    assert!(bls.iter().any(|b| b["blockId"] == "fts-core"));
    assert!(bls
        .iter()
        .any(|b| b["snippet"].as_str().unwrap_or("").contains("PKM Core")));

    // Lazy notes.mentions returns incoming alias mention AND outgoing Aho-Corasick mentions
    let mentions_target = notes
        .engine
        .command("notes.mentions", json!({ "path": "Specs/Notes Engine.md" }))
        .await
        .unwrap();
    let um = mentions_target["unlinkedMentions"].as_array().unwrap();
    assert_eq!(um.len(), 1);
    assert_eq!(um[0]["sourcePath"], "Weekly Sync.md");
    assert_eq!(um[0]["matchedTerm"], "PKM Core");

    let mentions_weekly = notes
        .engine
        .command("notes.mentions", json!({ "path": "Weekly Sync.md" }))
        .await
        .unwrap();
    let out_um = mentions_weekly["outgoingUnlinkedMentions"].as_array().unwrap();
    assert!(
        out_um
            .iter()
            .any(|h| h["targetPath"] == "Specs/Notes Engine.md" && h["matchedTerm"] == "PKM Core"),
        "expected outgoing unlinked mention via Aho-Corasick: {out_um:?}"
    );

    // External links parsed on Q4 Review (web + code + YAML url)
    let review_det = notes
        .engine
        .command("notes.get", json!({ "path": "Meetings/Q4 Review.md" }))
        .await
        .unwrap();
    let ext = review_det["externalLinks"].as_array().unwrap();
    assert!(ext.iter().any(|e| e["kind"] == "web" && e["inFrontmatter"] == true));
    assert!(ext.iter().any(|e| e["kind"] == "web" && e["target"] == "https://sqlite.org/fts5.html"));
    assert!(ext.iter().any(|e| e["kind"] == "code" && e["target"] == "crates/notes/src/vault.rs#L498"));

    // notes.anchors & notes.searchBlocks & notes.ensureBlockId
    let anchors = notes
        .engine
        .command("notes.anchors", json!({ "path": "Specs/Notes Engine.md" }))
        .await
        .unwrap();
    assert_eq!(anchors["headings"].as_array().unwrap().len(), 1);
    assert_eq!(anchors["blocks"].as_array().unwrap().len(), 1);
    let cands = anchors["candidates"].as_array().unwrap();
    let unindexed_line = cands
        .iter()
        .find(|c| c["blockId"].is_null())
        .expect("should include unindexed paragraph candidate")["line"]
        .as_u64()
        .unwrap();

    let stamped = notes
        .engine
        .command(
            "notes.ensureBlockId",
            json!({ "path": "Specs/Notes Engine.md", "line": unindexed_line }),
        )
        .await
        .unwrap();
    assert_eq!(stamped["changed"], true);
    let new_bid = stamped["blockId"].as_str().unwrap().to_string();
    assert_eq!(new_bid.len(), 6);

    let blk_search = notes
        .engine
        .command("notes.searchBlocks", json!({ "query": "fts-core" }))
        .await
        .unwrap();
    assert_eq!(blk_search["hits"][0]["blockId"], "fts-core");

    // Rename Notes Engine -> Core Engine: rewrites body wikilink, YAML quoted wikilink, AND standard MD relative link
    // while leaving aliases untouched!
    notes
        .engine
        .command(
            "notes.rename",
            json!({
                "fromPath": "Specs/Notes Engine.md",
                "toPath": "Specs/Core Engine.md",
                "updateLinks": true
            }),
        )
        .await
        .unwrap();

    let review_after = notes
        .engine
        .command("notes.get", json!({ "path": "Meetings/Q4 Review.md" }))
        .await
        .unwrap();
    let raw_after = review_after["raw"].as_str().unwrap();
    assert!(
        raw_after.contains("[[Core Engine#^fts-core]]"),
        "body block wikilink should be rewritten: {raw_after}"
    );
    assert!(
        raw_after.contains("../Specs/Core%20Engine.md#Architecture"),
        "standard markdown relative link should be rewritten: {raw_after}"
    );
    assert!(
        raw_after.contains("\"[[Core Engine]]\""),
        "YAML frontmatter wikilink should remain quoted and rewritten: {raw_after}"
    );

    let renamed_det = notes
        .engine
        .command("notes.get", json!({ "path": "Specs/Core Engine.md" }))
        .await
        .unwrap();
    assert_eq!(
        renamed_det["meta"]["aliases"],
        json!(["PKM Core", "Knowledge Engine"])
    );

    // Regression checks from Phase 1 code review:
    // 1. Table rows and $$ ... $$ display math blocks are excluded from block ID stamping
    let tricky_md = "# Tricky\n\n| Col A | Col B |\n| --- | --- |\n| val1 | val2 |\n\n$$\nx^2 + y^2 = z^2\n$$\n\nRegular paragraph line.\n";
    let tricky_blocks = crate::markdown::parse_blocks(tricky_md, 0);
    let tricky_cands = crate::markdown::extract_anchor_candidates(tricky_md, 0, &tricky_blocks);
    assert_eq!(tricky_cands.len(), 1);
    assert!(tricky_cands[0].preview.contains("Regular paragraph line"));
    assert!(crate::markdown::append_block_id_to_line(tricky_md, 3).is_none(), "table header must be rejected");
    assert!(crate::markdown::append_block_id_to_line(tricky_md, 5).is_none(), "table row must be rejected");
    assert!(crate::markdown::append_block_id_to_line(tricky_md, 8).is_none(), "math body must be rejected");
    assert!(crate::markdown::append_block_id_to_line(tricky_md, 11).is_some(), "normal paragraph allowed");

    // 2. Case-only rename rewrites standard Markdown relative link
    let case_raw = "See [Spec](./spec.md#Top).\n";
    let case_rewritten = crate::markdown::rewrite_all_links(case_raw, "Docs/Ref.md", "Docs/spec.md", "Docs/Spec.md")
        .expect("case-only rename should rewrite md link");
    assert!(case_rewritten.contains("./Spec.md#Top"), "got: {case_rewritten}");

    // 3. Alias containing `/` resolves cleanly, and non-markdown (.html) docs are skipped by unlinked_mentions
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Pipeline Guide",
                "properties": { "aliases": ["CI/CD"] },
                "body": "# Pipeline Guide\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Artifact Page",
                "docKind": "html",
                "raw": "<html><body><h1>Artifact</h1><p>Pipeline Guide mentioned in HTML</p></body></html>"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Slash Alias Caller",
                "body": "See [[CI/CD]] for deployment.\n"
            }),
        )
        .await
        .unwrap();
    let caller = notes
        .engine
        .command("notes.get", json!({ "path": "Slash Alias Caller.md", "includeUnlinkedMentions": false }))
        .await
        .unwrap();
    assert_eq!(caller["outlinks"][0]["resolvedPath"], "Pipeline Guide.md");
    let pipe_mentions = notes
        .engine
        .command("notes.mentions", json!({ "path": "Pipeline Guide.md" }))
        .await
        .unwrap();
    assert!(
        pipe_mentions["unlinkedMentions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m["sourcePath"].as_str().unwrap_or("").ends_with(".html")),
        "HTML docs must not appear as unlinked mention sources"
    );
}

#[tokio::test]
async fn phase2_embeds_streaming_media_and_bookmarks() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "TestPC").unwrap();
    let def_vault = notes.engine.resolve_vault(None).unwrap();
    let root = std::path::Path::new(&def_vault.root_path);

    // 1. Seed notes for whole-note, heading, block, and cyclic embeds
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "folder": "Specs",
                "title": "Transclude Source",
                "body": "# Transclude Source\n\nIntro line.\n\n## API Design\n\nEndpoint details here.\n\n### Sub Details\n\nNested under API Design.\n\n## Conclusion\n\nKey takeaway block. ^takeaway1\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Host Doc",
                "body": "# Host Doc\n\n![[Transclude Source#API Design]]\n\n![[Transclude Source#^takeaway1]]\n"
            }),
        )
        .await
        .unwrap();

    // Resolve heading section embed (includes H3 subsection, stops before H2 Conclusion)
    let hd_emb = notes
        .engine
        .command(
            "notes.resolveEmbed",
            json!({ "sourcePath": "Host Doc.md", "target": "Transclude Source#API Design" }),
        )
        .await
        .unwrap();
    assert_eq!(hd_emb["kind"], "note");
    assert_eq!(hd_emb["resolvedPath"], "Specs/Transclude Source.md");
    let hd_md = hd_emb["markdown"].as_str().unwrap();
    assert!(hd_md.contains("Endpoint details here."), "got: {hd_md}");
    assert!(hd_md.contains("Nested under API Design."), "got: {hd_md}");
    assert!(!hd_md.contains("Key takeaway block"), "should stop at next H2: {hd_md}");

    // Resolve block embed (strips trailing ^takeaway1)
    let blk_emb = notes
        .engine
        .command(
            "notes.resolveEmbed",
            json!({ "sourcePath": "Host Doc.md", "target": "Transclude Source#^takeaway1" }),
        )
        .await
        .unwrap();
    assert_eq!(blk_emb["kind"], "note");
    assert_eq!(blk_emb["markdown"].as_str().unwrap().trim(), "Key takeaway block.");

    // Cycle detection via ancestors
    let cyc = notes
        .engine
        .command(
            "notes.resolveEmbed",
            json!({
                "sourcePath": "Specs/Transclude Source.md",
                "target": "Host Doc",
                "ancestors": ["Host Doc.md", "Specs/Transclude Source.md"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(cyc["kind"], "cycle");

    // Batch resolution
    let batch = notes
        .engine
        .command(
            "notes.resolveEmbed",
            json!({
                "sourcePath": "Host Doc.md",
                "targets": ["Transclude Source#^takeaway1", "Nonexistent Note"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(batch["items"][0]["kind"], "note");
    assert_eq!(batch["items"][1]["kind"], "missing");

    // MCP `get` with `expandEmbeds: true`
    let mcp_get = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "sessionId": "s-p2",
            "tool": "notes_call",
            "arguments": {
                "action": "get",
                "args": { "path": "Host Doc.md", "expandEmbeds": true }
            }
        }),
    )
    .await
    .unwrap();
    let mcp_text = mcp_get["content"][0]["text"].as_str().unwrap();
    assert!(mcp_text.contains("Endpoint details here."), "expandEmbeds missing heading: {mcp_text}");
    assert!(mcp_text.contains("Key takeaway block."), "expandEmbeds missing block: {mcp_text}");

    // 2. Streaming PDF & safe SVG validation + chunked read
    std::fs::create_dir_all(root.join("attachments")).unwrap();
    let pdf_bytes = b"%PDF-1.4\n1 0 obj <<>> endobj\n%%EOF\n".repeat(40);
    std::fs::write(root.join("attachments/sample.pdf"), &pdf_bytes).unwrap();
    let stream_info = notes
        .engine
        .command("notes.assetStream", json!({ "relPath": "sample.pdf" }))
        .await
        .unwrap();
    assert_eq!(stream_info["kind"], "pdf");
    assert_eq!(stream_info["mimeType"], "application/pdf");
    assert_eq!(stream_info["sizeBytes"], pdf_bytes.len() as u64);

    let c1 = notes
        .engine
        .command("notes.assetChunk", json!({ "relPath": "sample.pdf", "offset": 0, "length": 100 }))
        .await
        .unwrap();
    assert_eq!(c1["length"], 100);
    assert_eq!(c1["eof"], false);
    let c2 = notes
        .engine
        .command("notes.assetChunk", json!({ "relPath": "sample.pdf", "offset": 100, "length": 10000 }))
        .await
        .unwrap();
    assert_eq!(c2["eof"], true);

    // Valid SVG succeeds; fake binary disguised as .svg is rejected
    std::fs::write(
        root.join("attachments/icon.svg"),
        b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"><circle r=\"4\"/></svg>",
    )
    .unwrap();
    let svg_info = notes
        .engine
        .command("notes.assetStream", json!({ "relPath": "icon.svg" }))
        .await
        .unwrap();
    assert_eq!(svg_info["mimeType"], "image/svg+xml");

    std::fs::write(root.join("attachments/fake.svg"), b"not an svg at all").unwrap();
    assert!(notes
        .engine
        .command("notes.assetStream", json!({ "relPath": "fake.svg" }))
        .await
        .is_err());

    // 3. Bookmarks: one-time .obsidian/bookmarks.json import (no resurrection after delete) + rename sync
    std::fs::create_dir_all(root.join(".obsidian")).unwrap();
    std::fs::write(
        root.join(".obsidian/bookmarks.json"),
        serde_json::to_string(&json!({
            "items": [
                { "type": "file", "path": "Specs/Transclude Source.md", "subpath": "#API Design", "title": "API Bookmark" },
                { "type": "search", "query": "tag:#arch", "title": "Arch Search" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let bm_list = notes.engine.command("notes.bookmarks.list", json!({})).await.unwrap();
    let bms = bm_list["bookmarks"].as_array().unwrap();
    assert_eq!(bms.len(), 2);
    assert_eq!(bms[0]["kind"], "heading");
    assert_eq!(bms[0]["path"], "Specs/Transclude Source.md");
    assert_eq!(bms[1]["kind"], "search");

    // Delete one imported bookmark and verify list does NOT resurrect it
    let del_id = bms[1]["id"].as_str().unwrap().to_string();
    notes
        .engine
        .command("notes.bookmarks.remove", json!({ "id": del_id }))
        .await
        .unwrap();
    let bm_list2 = notes.engine.command("notes.bookmarks.list", json!({})).await.unwrap();
    assert_eq!(bm_list2["bookmarks"].as_array().unwrap().len(), 1);

    // Rename note and verify bookmark path updates automatically
    notes
        .engine
        .command(
            "notes.rename",
            json!({
                "fromPath": "Specs/Transclude Source.md",
                "toPath": "Specs/Source Renamed.md",
                "updateLinks": true
            }),
        )
        .await
        .unwrap();
    let bm_list3 = notes.engine.command("notes.bookmarks.list", json!({})).await.unwrap();
    assert_eq!(bm_list3["bookmarks"][0]["path"], "Specs/Source Renamed.md");

    // Explicit reimport brings back the deleted Obsidian search bookmark without duplicating existing ones
    let reimp = notes
        .engine
        .command("notes.bookmarks.reimportObsidian", json!({}))
        .await
        .unwrap();
    assert_eq!(reimp["imported"].as_u64().unwrap() >= 1, true);

    // Phase 2 review regressions:
    // 1. UTF-8 SVG > 4 KiB with a 3-byte CJK char straddling byte offset 4096 is accepted cleanly
    let mut big_svg = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\"><text>");
    while big_svg.len() < 4095 {
        big_svg.push('a');
    }
    big_svg.push('中'); // straddles 4095..4098
    big_svg.push_str("</text></svg>");
    std::fs::write(root.join("attachments/cjk-boundary.svg"), big_svg.as_bytes()).unwrap();
    let big_svg_info = notes
        .engine
        .command("notes.assetStream", json!({ "relPath": "cjk-boundary.svg" }))
        .await
        .unwrap();
    assert_eq!(big_svg_info["mimeType"], "image/svg+xml");

    // 2. Magic/extension mismatch (PDF renamed to .png) is rejected
    std::fs::write(root.join("attachments/disguised.png"), b"%PDF-1.4\n%%EOF\n").unwrap();
    assert!(notes
        .engine
        .command("notes.assetStream", json!({ "relPath": "disguised.png" }))
        .await
        .is_err());

    // 3. Same-page self-recursive heading embed triggers cycle detection
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Self Loop",
                "body": "# Self Loop\n\n## LoopSec\n\n![[#LoopSec]]\n"
            }),
        )
        .await
        .unwrap();
    let self_cyc = notes
        .engine
        .command(
            "notes.resolveEmbed",
            json!({
                "sourcePath": "Self Loop.md",
                "target": "#LoopSec",
                "ancestors": ["Self Loop.md", "Self Loop.md#LoopSec"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(self_cyc["kind"], "cycle");

    // 4. Re-importing Obsidian groups does not duplicate groups, cyclic parentId is rejected, and permanent delete cleans bookmarks
    std::fs::write(
        root.join(".obsidian/bookmarks.json"),
        serde_json::to_string(&json!({
            "items": [
                {
                    "type": "group",
                    "title": "Core Group",
                    "items": [{ "type": "file", "path": "Self Loop.md" }]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    notes.engine.command("notes.bookmarks.reimportObsidian", json!({})).await.unwrap();
    notes.engine.command("notes.bookmarks.reimportObsidian", json!({})).await.unwrap();
    let all_bms = notes.engine.command("notes.bookmarks.list", json!({})).await.unwrap();
    let group_cnt = all_bms["bookmarks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["kind"] == "group" && b["title"] == "Core Group")
        .count();
    assert_eq!(group_cnt, 1, "re-importing Obsidian groups must not create duplicates");
    let gid = all_bms["bookmarks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["kind"] == "group" && b["title"] == "Core Group")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        notes
            .engine
            .command("notes.bookmarks.update", json!({ "id": gid, "parentId": gid }))
            .await
            .is_err(),
        "self-parent bookmark cycle must be rejected"
    );
    // Soft delete + empty trash cleans dead bookmarks
    notes
        .engine
        .command("notes.delete", json!({ "path": "Self Loop.md", "permanent": false }))
        .await
        .unwrap();
    notes.engine.command("notes.trash.empty", json!({})).await.unwrap();
    let after_trash = notes.engine.command("notes.bookmarks.list", json!({})).await.unwrap();
    assert!(
        after_trash["bookmarks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| !b["path"].as_str().unwrap_or("").contains("Self Loop")),
        "emptying trash must purge dead bookmarks"
    );
}

#[tokio::test]
async fn phase3_fts5_search_operators_and_pdf_index() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let app_dir = tmp.path().join("app");
    let notes = crate::start(&hub, &app_dir, "test-box").unwrap();

    // 1. Independent notes-search.db exists alongside notes.db
    assert!(
        app_dir.join("notes-search.db").exists(),
        "notes-search.db must live separately next to notes.db"
    );

    // Seed diverse notes
    let arch_raw = "\
---
status: in_progress
owner: alice
tags:
  - arch/search
  - backend
---
# Search Engine

We use an independent FTS5 research index for 双向链接 and 双链 recall.

## Auth Flow

Verify JWT Token on gateway entry.
### Sub Auth
Refresh Token rotation with Redis timeout budget.

## Storage

Redis cache layer without latency mentions.
Error code ERR-503 on overload.

## Tasks

- [ ] Deploy Redis cache cluster
- [x] Benchmark FTS5 trigram index

```markdown
- [ ] Fake task inside code fence should be ignored
```

Emoji line 🚀 双向链接 exact highlight check.
";
    notes
        .engine
        .command(
            "notes.create",
            json!({ "title": "Search Design", "folder": "Projects/Core", "raw": arch_raw }),
        )
        .await
        .unwrap();

    let draft_raw = "\
---
status: done
tags:
  - archive
---
# Legacy Notes

Old alpha notes discussing or as a normal word.
Paragraph one has alpha only.

Paragraph two has beta only.
- [ ] Unchecked legacy task
";
    notes
        .engine
        .command(
            "notes.create",
            json!({ "title": "Legacy Draft", "folder": "Archive", "raw": draft_raw }),
        )
        .await
        .unwrap();

    // Create a notebook (.ipynb) to verify cellIndex / cellLine search
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Benchmarks",
                "docKind": "notebook",
                "cells": [
                    { "cellType": "markdown", "source": "# Notebook Heading\nIntro text" },
                    { "cellType": "code", "source": "x = 1\nlatency_ms = measure_fts5_trigram()" }
                ]
            }),
        )
        .await
        .unwrap();

    // Verify FTS5 incremental sync populated search_docs
    assert!(notes.engine.search_db.indexed_doc_count("default").unwrap() >= 3);

    // 2. Boolean + negation: `(alpha OR JWT) -tag:#archive` -> only Search Design
    let r_bool = notes
        .engine
        .command("notes.search", json!({ "query": "(alpha OR JWT) -tag:#archive" }))
        .await
        .unwrap();
    let hits = r_bool["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["meta"]["title"], "Search Design");

    // 3. Subtree tag + YAML property operator (pure metadata Stage 1 pruning)
    let r_meta = notes
        .engine
        .command("notes.search", json!({ "query": "tag:#arch [status:in_progress] [owner]" }))
        .await
        .unwrap();
    assert_eq!(r_meta["hits"].as_array().unwrap().len(), 1);
    assert_eq!(r_meta["hits"][0]["meta"]["title"], "Search Design");

    // 4. Case sensitivity: `match-case:Token` matches, `match-case:TOKEN` does not
    let r_cs_ok = notes
        .engine
        .command("notes.search", json!({ "query": "match-case:Token" }))
        .await
        .unwrap();
    assert_eq!(r_cs_ok["hits"].as_array().unwrap().len(), 1);
    let r_cs_miss = notes
        .engine
        .command("notes.search", json!({ "query": "match-case:TOKEN" }))
        .await
        .unwrap();
    assert_eq!(r_cs_miss["hits"].as_array().unwrap().len(), 0);

    // 5. Regex + invalid regex graceful error
    let r_re = notes
        .engine
        .command("notes.search", json!({ "query": "/err-\\d{3}/i" }))
        .await
        .unwrap();
    assert_eq!(r_re["hits"].as_array().unwrap().len(), 1);
    let r_re_bad = notes
        .engine
        .command("notes.search", json!({ "query": "/[unclosed/" }))
        .await
        .unwrap();
    assert!(r_re_bad["error"].as_str().is_some());

    // 6. Structural `line:`, `block:`, `section:`
    let r_line_ok = notes
        .engine
        .command("notes.search", json!({ "query": "line:(Redis timeout)" }))
        .await
        .unwrap();
    assert_eq!(r_line_ok["hits"].as_array().unwrap().len(), 1);
    let line_matches = r_line_ok["hits"][0]["matches"].as_array().unwrap();
    assert_eq!(line_matches.len(), 1);
    // Physical line number includes 7 YAML frontmatter lines (--- ... ---)
    let hit_line = line_matches[0]["line"].as_u64().unwrap() as usize;
    assert!(hit_line > 10, "line number must include frontmatter offset, got {hit_line}");

    // `block:(alpha beta)` must NOT match across a blank line
    let r_block_miss = notes
        .engine
        .command("notes.search", json!({ "query": "block:(alpha beta)" }))
        .await
        .unwrap();
    assert_eq!(r_block_miss["hits"].as_array().unwrap().len(), 0);

    // `section:(Auth JWT)` matches under `## Auth Flow`, and `section:(JWT ERR-503)` does NOT match
    // across sibling sections even when the document begins with an `# H1` title.
    let r_sec_ok = notes
        .engine
        .command("notes.search", json!({ "query": "section:(Auth JWT)" }))
        .await
        .unwrap();
    assert_eq!(r_sec_ok["hits"].as_array().unwrap().len(), 1);
    let r_sec_miss = notes
        .engine
        .command("notes.search", json!({ "query": "section:(JWT ERR-503)" }))
        .await
        .unwrap();
    assert_eq!(r_sec_miss["hits"].as_array().unwrap().len(), 0);

    // 7. Task operators (ignoring fenced fake task)
    let r_todo = notes
        .engine
        .command("notes.search", json!({ "query": "task-todo:Redis" }))
        .await
        .unwrap();
    assert_eq!(r_todo["hits"].as_array().unwrap().len(), 1);
    let r_fake_task = notes
        .engine
        .command("notes.search", json!({ "query": "task-todo:Fake" }))
        .await
        .unwrap();
    assert_eq!(r_fake_task["hits"].as_array().unwrap().len(), 0);
    let r_done = notes
        .engine
        .command("notes.search", json!({ "query": "task-done:trigram" }))
        .await
        .unwrap();
    assert_eq!(r_done["hits"].as_array().unwrap().len(), 1);

    // 8. Infix ASCII (`search` matches `research`), 4-char CJK (FTS5 trigram), 2-char CJK, and UTF-16 emoji highlight range
    let r_infix = notes
        .engine
        .command("notes.search", json!({ "query": "search path:Projects/Core" }))
        .await
        .unwrap();
    assert_eq!(r_infix["hits"].as_array().unwrap().len(), 1);

    let r_cjk2 = notes
        .engine
        .command("notes.search", json!({ "query": "双链" }))
        .await
        .unwrap();
    assert_eq!(r_cjk2["hits"].as_array().unwrap().len(), 1);

    let r_emoji = notes
        .engine
        .command("notes.search", json!({ "query": "line:(🚀 双向链接)" }))
        .await
        .unwrap();
    let em_match = &r_emoji["hits"][0]["matches"][0];
    let em_text = em_match["text"].as_str().unwrap();
    let em_ranges = em_match["ranges"].as_array().unwrap();
    assert!(em_ranges.len() >= 2);
    // Verify UTF-16 slices decode back cleanly to 🚀 and 双向链接
    let utf16: Vec<u16> = em_text.encode_utf16().collect();
    let sliced: Vec<String> = em_ranges
        .iter()
        .map(|r| {
            let s = r[0].as_u64().unwrap() as usize;
            let e = r[1].as_u64().unwrap() as usize;
            String::from_utf16(&utf16[s..e]).unwrap()
        })
        .collect();
    assert!(sliced.contains(&"🚀".to_string()));
    assert!(sliced.contains(&"双向链接".to_string()));

    // 9. Notebook cellIndex & cellLine search
    let r_nb = notes
        .engine
        .command("notes.search", json!({ "query": "measure_fts5_trigram" }))
        .await
        .unwrap();
    assert_eq!(r_nb["hits"].as_array().unwrap().len(), 1);
    assert_eq!(r_nb["hits"][0]["matches"][0]["cellIndex"], 1);
    assert_eq!(r_nb["hits"][0]["matches"][0]["cellLine"], 2);

    // 10. PDF per-page indexing & search via notes.pdf.indexText (with etag dedupe)
    let pdf_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"%PDF-1.7\n%%EOF\n",
    );
    let up_pdf = notes
        .engine
        .command(
            "notes.uploadAsset",
            json!({ "filename": "whitepaper.pdf", "dataBase64": pdf_b64, "mimeType": "application/pdf" }),
        )
        .await
        .unwrap();
    let pdf_rel = up_pdf["relPath"].as_str().unwrap().to_string();
    let idx1 = notes
        .engine
        .command(
            "notes.pdf.indexText",
            json!({
                "relPath": pdf_rel,
                "pages": [
                    { "page": 1, "text": "Introduction to distributed consensus." },
                    { "page": 4, "text": "QuantumRaft protocol achieves linearizability." }
                ]
            }),
        )
        .await
        .unwrap();
    assert_eq!(idx1["indexedPages"], 2);
    assert_eq!(idx1["cached"], false);
    let idx2 = notes
        .engine
        .command(
            "notes.pdf.indexText",
            json!({
                "relPath": pdf_rel,
                "pages": [{ "page": 1, "text": "Should be skipped because etag unchanged" }]
            }),
        )
        .await
        .unwrap();
    assert_eq!(idx2["cached"], true);

    let r_pdf = notes
        .engine
        .command("notes.search", json!({ "query": "QuantumRaft" }))
        .await
        .unwrap();
    let pdf_hits = r_pdf["hits"].as_array().unwrap();
    assert_eq!(pdf_hits.len(), 1);
    assert_eq!(pdf_hits[0]["meta"]["docKind"], "pdf");
    assert_eq!(pdf_hits[0]["matches"][0]["page"], 4);

    // 11. MCP `search` exposes structured line hits
    let mcp_res = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "arguments": { "action": "search", "args": { "query": "line:(Redis timeout)" } }
        }),
    )
    .await
    .unwrap();
    let mcp_txt = mcp_res["content"][0]["text"].as_str().unwrap();
    let mcp_json: Value = serde_json::from_str(mcp_txt).unwrap();
    assert_eq!(mcp_json["totalNotes"], 1);
    assert_eq!(mcp_json["hits"][0]["matches"].as_array().unwrap().len(), 1);

    // 12. Round-1 review regressions:
    // (a) `project` and `#`-prefixed YAML tags recall cleanly via FTS5 `search_fts`
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Project Meta Only",
                "raw": "---\nproject: ApolloMission\ntags:\n  - telemetry\n---\nPlain body text without project or tag word.\n"
            }),
        )
        .await
        .unwrap();
    let r_proj = notes
        .engine
        .command("notes.search", json!({ "query": "ApolloMission" }))
        .await
        .unwrap();
    assert_eq!(r_proj["hits"].as_array().unwrap().len(), 1);
    let r_hash_tag = notes
        .engine
        .command("notes.search", json!({ "query": "#telemetry" }))
        .await
        .unwrap();
    assert_eq!(r_hash_tag["hits"].as_array().unwrap().len(), 1);

    // (b) HTML Stage 1 & Stage 2 prose alignment (entity decoding + inline tags + script exclusion)
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Sales Report",
                "docKind": "html",
                "raw": "<!doctype html><html><body>\n<script>const hiddenSecret = 'NeverMatchMe';</script>\n<p><b>Sales</b> &amp; Marketing Dashboard</p>\n</body></html>"
            }),
        )
        .await
        .unwrap();
    let r_html_ok = notes
        .engine
        .command("notes.search", json!({ "query": "\"Sales & Marketing\"" }))
        .await
        .unwrap();
    assert_eq!(r_html_ok["hits"].as_array().unwrap().len(), 1);
    let r_html_script = notes
        .engine
        .command("notes.search", json!({ "query": "/NeverMatchMe/" }))
        .await
        .unwrap();
    assert_eq!(r_html_script["hits"].as_array().unwrap().len(), 0);

    // (c) Parser resilience: empty operators `line:() Redis`, `tag:# Redis`, and stray `)` never drop trailing terms
    let r_empty_op = notes
        .engine
        .command("notes.search", json!({ "query": "line:() tag:# Redis" }))
        .await
        .unwrap();
    assert_eq!(r_empty_op["hits"].as_array().unwrap().len(), 1);
    let r_stray_paren = notes
        .engine
        .command("notes.search", json!({ "query": "JWT) Redis" }))
        .await
        .unwrap();
    assert_eq!(r_stray_paren["hits"].as_array().unwrap().len(), 1);

    // (d) `ignore-case:/regex/`, `line:-foo` unary negation, and structured `errorDetail.key`
    let r_ic_re = notes
        .engine
        .command("notes.search", json!({ "query": "ignore-case:(/token/)" }))
        .await
        .unwrap();
    assert_eq!(r_ic_re["hits"].as_array().unwrap().len(), 1);
    let r_line_neg = notes
        .engine
        .command("notes.search", json!({ "query": "line:(Redis -timeout)" }))
        .await
        .unwrap();
    assert_eq!(r_line_neg["hits"].as_array().unwrap().len(), 1);
    assert_eq!(r_re_bad["errorDetail"]["key"], "notes.invalidSearchRegex");

    // (e) Deleted PDF file is pruned instead of returning stale ghost hits
    let def_vault = notes.engine.resolve_vault(None).unwrap();
    let abs_pdf = crate::vault::resolve_in_vault(std::path::Path::new(&def_vault.root_path), &pdf_rel, false).unwrap();
    std::fs::remove_file(&abs_pdf).unwrap();
    let r_pdf_gone = notes
        .engine
        .command("notes.search", json!({ "query": "QuantumRaft" }))
        .await
        .unwrap();
    assert_eq!(r_pdf_gone["hits"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn phase4_graph_compact_filters_directions_and_prefs() {
    let tmp = TempDir::new().unwrap();
    let hub = ClientHub::new(tmp.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &tmp.path().join("app"), "test-box").unwrap();

    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Hub Note",
                "raw": "---\ncreated: 2024-01-15\ntags:\n  - core\n---\nLinks to [[Child Note]], [[Ghost Unresolved]], and ![[diagram.png]].\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Child Note",
                "raw": "---\ncreated: 2024-06-20\n---\nBack to [[Hub Note]].\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Orphan Note",
                "raw": "---\ncreated: 2025-01-01\ntags:\n  - solo\n---\nNo links at all.\n"
            }),
        )
        .await
        .unwrap();

    // Link an AI session to Hub Note
    notes
        .engine
        .command(
            "notes.links.add",
            json!({
                "path": "Hub Note.md",
                "hostId": "local",
                "sessionId": "sess-graph-1",
                "role": "ref",
                "title": "Graph Planning Session"
            }),
        )
        .await
        .unwrap();

    // 1. Backward-compatible default call returns `edges` (not `edgePairs`)
    let legacy = notes.engine.command("notes.graph", json!({})).await.unwrap();
    assert!(legacy["edges"].as_array().unwrap().len() >= 2);
    assert!(legacy.get("edgePairs").is_none());

    // 2. Compact mode with unresolved + attachments + sessions + YAML `created` preference
    let compact = notes
        .engine
        .command(
            "notes.graph",
            json!({
                "compact": true,
                "includeOrphans": false,
                "includeUnresolved": true,
                "includeAttachments": true,
                "includeSessions": true
            }),
        )
        .await
        .unwrap();
    let nodes = compact["nodes"].as_array().unwrap();
    let pairs = compact["edgePairs"].as_array().unwrap();
    assert!(compact["edges"].as_array().unwrap().is_empty());
    assert!(!pairs.is_empty());
    assert!(nodes.iter().all(|n| n["title"] != "Orphan Note"));
    assert!(nodes.iter().any(|n| n["kind"] == "unresolved" && n["title"] == "Ghost Unresolved"));
    assert!(nodes.iter().any(|n| n["kind"] == "attachment" && n["title"] == "diagram.png"));
    assert!(nodes.iter().any(|n| n["kind"] == "session" && n["title"] == "Graph Planning Session"));
    let hub_node = nodes.iter().find(|n| n["title"] == "Hub Note").unwrap();
    let child_node = nodes.iter().find(|n| n["title"] == "Child Note").unwrap();
    assert!(
        hub_node["createdAt"].as_i64().unwrap() < child_node["createdAt"].as_i64().unwrap(),
        "YAML `created` dates must order Hub Note (2024-01-15) before Child Note (2024-06-20)"
    );
    // Validate every compact edge pair indexes validly into `nodes`
    for pair in pairs {
        let a = pair[0].as_u64().unwrap() as usize;
        let b = pair[1].as_u64().unwrap() as usize;
        assert!(a < nodes.len() && b < nodes.len() && a != b);
    }

    // 3. Query filter restricts graph nodes (`tag:#solo` -> only Orphan Note)
    let filtered = notes
        .engine
        .command("notes.graph", json!({ "compact": true, "query": "tag:#solo" }))
        .await
        .unwrap();
    let fnodes = filtered["nodes"].as_array().unwrap();
    assert_eq!(fnodes.len(), 1);
    assert_eq!(fnodes[0]["title"], "Orphan Note");

    // 4. Local directional graph (`out` vs `in`)
    notes
        .engine
        .command(
            "notes.create",
            json!({ "title": "Leaf Out", "body": "Target only." }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({ "title": "One Way", "body": "Points to [[Leaf Out]]." }),
        )
        .await
        .unwrap();
    let dir_out = notes
        .engine
        .command("notes.graph", json!({ "path": "One Way.md", "depth": 1, "direction": "out" }))
        .await
        .unwrap();
    assert!(dir_out["nodes"].as_array().unwrap().iter().any(|n| n["title"] == "Leaf Out"));
    let dir_in = notes
        .engine
        .command("notes.graph", json!({ "path": "One Way.md", "depth": 1, "direction": "in" }))
        .await
        .unwrap();
    assert!(!dir_in["nodes"].as_array().unwrap().iter().any(|n| n["title"] == "Leaf Out"));

    // Bidirectional local graph (`Hub Note <-> Child Note`): `out` keeps ONLY `Hub -> Child`, `in` keeps ONLY `Child -> Hub`
    let bi_out = notes
        .engine
        .command("notes.graph", json!({ "path": "Hub Note.md", "depth": 1, "direction": "out" }))
        .await
        .unwrap();
    let bi_out_edges = bi_out["edges"].as_array().unwrap();
    assert_eq!(bi_out_edges.len(), 1);
    assert_eq!(bi_out_edges[0]["source"], "Hub Note.md");
    assert_eq!(bi_out_edges[0]["target"], "Child Note.md");

    let bi_in = notes
        .engine
        .command("notes.graph", json!({ "path": "Hub Note.md", "depth": 1, "direction": "in" }))
        .await
        .unwrap();
    let bi_in_edges = bi_in["edges"].as_array().unwrap();
    assert_eq!(bi_in_edges.len(), 1);
    assert_eq!(bi_in_edges[0]["source"], "Child Note.md");
    assert_eq!(bi_in_edges[0]["target"], "Hub Note.md");

    // Invalid regex query filter returns empty graph instead of flashing the entire unfiltered vault
    let bad_q = notes
        .engine
        .command("notes.graph", json!({ "compact": true, "query": "/[unclosed/" }))
        .await
        .unwrap();
    assert!(bad_q["nodes"].as_array().unwrap().is_empty());

    // Note linked only to an unresolved target stays visible when `includeOrphans: false, includeUnresolved: true`
    notes
        .engine
        .command("notes.create", json!({ "title": "Ghost Linker", "body": "Only links [[Missing Target]]." }))
        .await
        .unwrap();
    let ghost_keep = notes
        .engine
        .command("notes.graph", json!({ "compact": true, "includeOrphans": false, "includeUnresolved": true }))
        .await
        .unwrap();
    assert!(ghost_keep["nodes"].as_array().unwrap().iter().any(|n| n["title"] == "Ghost Linker"));

    // 5. Graph preferences round-trip persistence in notes.db kv
    notes
        .engine
        .command(
            "notes.graph.savePrefs",
            json!({
                "prefs": {
                    "colorGroups": [{ "query": "tag:#core", "color": "#ef4444" }],
                    "repelForce": 420
                }
            }),
        )
        .await
        .unwrap();
    let loaded = notes.engine.command("notes.graph.getPrefs", json!({})).await.unwrap();
    assert_eq!(loaded["prefs"]["repelForce"], 420);
    assert_eq!(loaded["prefs"]["colorGroups"][0]["query"], "tag:#core");
}

#[tokio::test]
async fn phase6_json_canvas_crud_search_links_rename_cycles_and_mcp() {
    let dir = TempDir::new().unwrap();
    let hub = ClientHub::new(dir.path().join("client"), None, false, Arc::new(|_| {}));
    let notes = crate::start(&hub, &dir.path().join("app"), "test-pc").unwrap();

    // Create supporting Markdown notes
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "folder": "Specs",
                "title": "Design Spec",
                "body": "# Design Spec\n\nCore architecture notes.\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Linked Target",
                "body": "# Linked Target\n\nReferenced from canvas text card.\n"
            }),
        )
        .await
        .unwrap();

    // 1. Create a lossless JSON Canvas 1.0 document containing unknown plugin metadata
    let raw_canvas = serde_json::to_string_pretty(&json!({
        "customRootMeta": { "owner": "phase6" },
        "nodes": [
            {
                "id": "grp-1",
                "type": "group",
                "x": -40,
                "y": -40,
                "width": 760,
                "height": 420,
                "label": "Core Cluster",
                "color": "4",
                "customGroupFlag": true
            },
            {
                "id": "txt-1",
                "type": "text",
                "x": 0,
                "y": 0,
                "width": 300,
                "height": 180,
                "text": "## Overview\n- [ ] Verify canvas indexing #canvas-tag\nSee [[Linked Target]]",
                "customNodeTag": "keep-me"
            },
            {
                "id": "file-1",
                "type": "file",
                "x": 380,
                "y": 0,
                "width": 300,
                "height": 220,
                "file": "Specs/Design Spec.md",
                "subpath": "#Design Spec"
            },
            {
                "id": "lnk-1",
                "type": "link",
                "x": 0,
                "y": 240,
                "width": 300,
                "height": 110,
                "url": "https://jsoncanvas.org/spec/1.0/"
            }
        ],
        "edges": [
            {
                "id": "edge-1",
                "fromNode": "txt-1",
                "fromSide": "right",
                "toNode": "file-1",
                "toSide": "left",
                "toEnd": "arrow",
                "label": "implements",
                "customEdgeMeta": 42
            }
        ]
    }))
    .unwrap();

    let created = notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "System Map",
                "docKind": "canvas",
                "raw": raw_canvas
            }),
        )
        .await
        .unwrap();
    assert_eq!(created["note"]["meta"]["docKind"], "canvas");
    assert_eq!(created["note"]["meta"]["path"], "System Map.canvas");
    assert_eq!(created["note"]["meta"]["checksTotal"], 1);
    assert_eq!(created["note"]["meta"]["checksDone"], 0);

    // 2. Search Pro indexes group labels, text card prose, and edge labels
    let s_group = notes
        .engine
        .command("notes.search", json!({ "query": "\"Core Cluster\"" }))
        .await
        .unwrap();
    assert!(
        s_group["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["meta"]["path"] == "System Map.canvas"),
        "group label should be searchable"
    );
    let s_edge = notes
        .engine
        .command("notes.search", json!({ "query": "implements" }))
        .await
        .unwrap();
    assert!(
        s_edge["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["meta"]["path"] == "System Map.canvas"),
        "edge label should be searchable"
    );

    // 3. Backlinks & Graph reflect both `file` card and `text` card wikilink
    let mentions = notes
        .engine
        .command("notes.mentions", json!({ "path": "Specs/Design Spec.md" }))
        .await
        .unwrap();
    assert!(
        mentions["backlinks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["sourcePath"] == "System Map.canvas"),
        "file card should appear in target note backlinks"
    );
    let graph = notes
        .engine
        .command("notes.graph", json!({ "compact": true }))
        .await
        .unwrap();
    let gnodes = graph["nodes"].as_array().unwrap();
    let idx_canvas = gnodes.iter().position(|n| n["path"] == "System Map.canvas").unwrap();
    let idx_spec = gnodes.iter().position(|n| n["path"] == "Specs/Design Spec.md").unwrap();
    let idx_linked = gnodes.iter().position(|n| n["path"] == "Linked Target.md").unwrap();
    let pairs = graph["edgePairs"].as_array().unwrap();
    assert!(pairs.iter().any(|p| p[0] == idx_canvas && p[1] == idx_spec));
    assert!(pairs.iter().any(|p| p[0] == idx_canvas && p[1] == idx_linked));

    // 4. Non-recursive embed summary for `![[System Map.canvas]]`
    let emb = notes
        .engine
        .command(
            "notes.resolveEmbed",
            json!({ "target": "System Map.canvas", "ancestors": [] }),
        )
        .await
        .unwrap();
    assert_eq!(emb["kind"], "canvas");
    assert_eq!(emb["resolvedPath"], "System Map.canvas");

    // 5. Rename note & folder -> `.canvas` file cards + text wikilinks update losslessly
    notes
        .engine
        .command(
            "notes.rename",
            json!({
                "fromPath": "Specs/Design Spec.md",
                "toPath": "Specs/Architecture Spec.md",
                "updateLinks": true
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.folder.rename",
            json!({
                "fromPath": "Specs",
                "toPath": "Docs",
                "updateLinks": true
            }),
        )
        .await
        .unwrap();
    let after_ren = notes
        .engine
        .command("notes.get", json!({ "path": "System Map.canvas" }))
        .await
        .unwrap();
    let parsed_after: Value = serde_json::from_str(after_ren["raw"].as_str().unwrap()).unwrap();
    assert_eq!(parsed_after["customRootMeta"]["owner"], "phase6");
    let file_node = parsed_after["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "file-1")
        .unwrap();
    assert_eq!(file_node["file"], "Docs/Architecture Spec.md");
    assert_eq!(file_node["subpath"], "#Design Spec");

    // 6. Cycle detection blocks self-reference and 2-canvas cycle
    let self_cycle_raw = serde_json::to_string(&json!({
        "nodes": [{
            "id": "self-1", "type": "file", "x": 0, "y": 0, "width": 300, "height": 200,
            "file": "System Map.canvas"
        }],
        "edges": []
    }))
    .unwrap();
    let self_err = notes
        .engine
        .command("notes.save", json!({ "path": "System Map.canvas", "raw": self_cycle_raw }))
        .await
        .unwrap_err();
    assert!(self_err.to_string().contains("cycle"));

    // Create Canvas B pointing to System Map.canvas, then attempt System Map -> Canvas B (2-cycle)
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Board B",
                "docKind": "canvas",
                "nodes": [{
                    "id": "ref-a", "type": "file", "x": 0, "y": 0, "width": 300, "height": 200,
                    "file": "System Map.canvas"
                }]
            }),
        )
        .await
        .unwrap();
    let two_cycle_raw = serde_json::to_string(&json!({
        "nodes": [{
            "id": "ref-b", "type": "file", "x": 0, "y": 0, "width": 300, "height": 200,
            "file": "Board B.canvas"
        }],
        "edges": []
    }))
    .unwrap();
    assert!(notes
        .engine
        .command("notes.save", json!({ "path": "System Map.canvas", "raw": two_cycle_raw }))
        .await
        .is_err());

    // 7. MCP get_canvas, create_canvas, patch_canvas (lossless + cascading delete + cycle guard + patch_text reject)
    let mcp_get = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "sessionId": "s-canvas",
            "arguments": { "action": "get_canvas", "args": { "path": "System Map.canvas" } }
        }),
    )
    .await
    .unwrap();
    assert_ne!(mcp_get["isError"], true);
    let get_json: Value = serde_json::from_str(mcp_get["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(get_json["artifact"]["docKind"], "canvas");
    assert_eq!(get_json["nodeCount"], 4);

    let mcp_patch = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "sessionId": "s-canvas",
            "arguments": {
                "action": "patch_canvas",
                "args": {
                    "path": "System Map.canvas",
                    "updateNodes": [{ "id": "txt-1", "text": "## Updated Overview\nAll green" }],
                    "addNodes": [{ "id": "txt-2", "type": "text", "text": "New card", "x": 760, "y": 0, "width": 260, "height": 140 }],
                    "addEdges": [{ "fromNode": "file-1", "toNode": "txt-2", "label": "feeds" }],
                    "removeNodes": ["lnk-1"]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_ne!(mcp_patch["isError"], true);

    let after_patch = notes
        .engine
        .command("notes.get", json!({ "path": "System Map.canvas" }))
        .await
        .unwrap();
    let parsed_patch: Value = serde_json::from_str(after_patch["raw"].as_str().unwrap()).unwrap();
    // Unknown fields preserved after MCP patch
    assert_eq!(parsed_patch["customRootMeta"]["owner"], "phase6");
    let txt1 = parsed_patch["nodes"].as_array().unwrap().iter().find(|n| n["id"] == "txt-1").unwrap();
    assert_eq!(txt1["customNodeTag"], "keep-me");
    assert_eq!(txt1["text"], "## Updated Overview\nAll green");
    assert!(parsed_patch["nodes"].as_array().unwrap().iter().any(|n| n["id"] == "txt-2"));
    assert!(!parsed_patch["nodes"].as_array().unwrap().iter().any(|n| n["id"] == "lnk-1"));
    assert_eq!(parsed_patch["edges"].as_array().unwrap().len(), 2);

    // patch_text must reject .canvas files
    let bad_patch_text = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "sessionId": "s-canvas",
            "arguments": {
                "action": "patch_text",
                "args": { "path": "System Map.canvas", "oldText": "Overview", "newText": "Broken" }
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(bad_patch_text["isError"], true);

    // MCP create_canvas in plan mode (ArtifactsOnly) routes cleanly under AI Artifacts/
    notes.engine.observe(
        "local",
        "session.updated",
        &json!({ "id": "s-plan-c", "permissionMode": "plan" }),
    );
    let mcp_create_plan = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "sessionId": "s-plan-c",
            "projectName": "demo",
            "arguments": {
                "action": "create_canvas",
                "args": {
                    "title": "Plan Map",
                    "nodes": [{ "id": "n1", "type": "text", "text": "Step 1" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_ne!(mcp_create_plan["isError"], true);
    let plan_json: Value = serde_json::from_str(mcp_create_plan["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(plan_json["artifact"]["docKind"], "canvas");
    assert!(plan_json["artifact"]["path"].as_str().unwrap().starts_with("AI Artifacts/"));

    // 8. Round-1 review regressions:
    // (a) Renaming a .canvas keeps `.canvas` (never `.canvas.md`), preserves explicit `.canvas` links,
    //     and renaming a same-stem .md note never corrupts `![[...canvas]]`.
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "Board Host",
                "body": "Embed board: ![[System Map.canvas]] and note: [[System Map.md]].\n"
            }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.create",
            json!({ "title": "System Map", "body": "# Same Stem Note\n" }),
        )
        .await
        .unwrap();
    notes
        .engine
        .command(
            "notes.rename",
            json!({ "fromPath": "System Map.md", "toPath": "System Note.md", "updateLinks": true }),
        )
        .await
        .unwrap();
    let host_after_md = notes
        .engine
        .command("notes.get", json!({ "path": "Board Host.md" }))
        .await
        .unwrap();
    assert!(host_after_md["body"].as_str().unwrap().contains("![[System Map.canvas]]"));
    assert!(host_after_md["body"].as_str().unwrap().contains("[[System Note.md]]"));

    let ren_canvas = notes
        .engine
        .command(
            "notes.rename",
            json!({ "fromPath": "System Map.canvas", "toPath": "Boards/Arch Map", "updateLinks": true }),
        )
        .await
        .unwrap();
    assert_eq!(ren_canvas["note"]["meta"]["path"], "Boards/Arch Map.canvas");
    assert_eq!(ren_canvas["note"]["meta"]["docKind"], "canvas");
    // Cross-format rename rejected
    assert!(notes
        .engine
        .command(
            "notes.rename",
            json!({ "fromPath": "Boards/Arch Map.canvas", "toPath": "Boards/Arch Map.md" }),
        )
        .await
        .is_err());
    let host_after_canvas = notes
        .engine
        .command("notes.get", json!({ "path": "Board Host.md" }))
        .await
        .unwrap();
    assert!(host_after_canvas["body"]
        .as_str()
        .unwrap()
        .contains("![[Boards/Arch Map.canvas]]"));
    // Extensionless subpath resolve_wikilink finds `.canvas`
    let sub_embed = notes
        .engine
        .command(
            "notes.resolveEmbed",
            json!({ "sourcePath": "Board Host.md", "target": "Boards/Arch Map" }),
        )
        .await
        .unwrap();
    assert_eq!(sub_embed["kind"], "canvas");

    // (b) Normalized path cycle bypass (`./` and `sub/../`) is rejected, while plain text-card
    //     `[[...canvas]]` mention does NOT falsely block an acyclic file card.
    let dot_cycle_raw = serde_json::to_string(&json!({
        "nodes": [{
            "id": "dot-1", "type": "file", "x": 0, "y": 0, "width": 280, "height": 180,
            "file": "./Boards/sub/../Arch Map.canvas"
        }],
        "edges": []
    }))
    .unwrap();
    assert!(notes
        .engine
        .command("notes.save", json!({ "path": "Boards/Arch Map.canvas", "raw": dot_cycle_raw }))
        .await
        .is_err());

    // Text-only mention of Arch Map inside TextMentionBoard.canvas must not trigger false cycle
    notes
        .engine
        .command(
            "notes.create",
            json!({
                "title": "TextMentionBoard",
                "docKind": "canvas",
                "nodes": [{
                    "id": "m1", "type": "text", "x": 0, "y": 0, "width": 260, "height": 120,
                    "text": "See [[Boards/Arch Map.canvas]] for context."
                }]
            }),
        )
        .await
        .unwrap();
    let non_cycle_raw = serde_json::to_string(&json!({
        "nodes": [{
            "id": "f-ok", "type": "file", "x": 0, "y": 0, "width": 260, "height": 140,
            "file": "TextMentionBoard.canvas"
        }],
        "edges": []
    }))
    .unwrap();
    notes
        .engine
        .command("notes.save", json!({ "path": "Boards/Arch Map.canvas", "raw": non_cycle_raw }))
        .await
        .unwrap();

    // (c) `create_artifact(format="canvas")` routes under `AI Artifacts/` even in normal Full mode
    let mcp_art_full = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "sessionId": "s-canvas",
            "projectName": "demo",
            "arguments": {
                "action": "create_artifact",
                "args": {
                    "format": "canvas",
                    "title": "Full Mode Artifact Board",
                    "nodes": [{ "id": "a1", "type": "text", "text": "Artifact node" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    assert_ne!(mcp_art_full["isError"], true);
    let art_full_json: Value =
        serde_json::from_str(mcp_art_full["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(art_full_json["artifact"]["path"]
        .as_str()
        .unwrap()
        .starts_with("AI Artifacts/"));

    // (d) Confirm-mode `get_canvas` reads staged `pendingCreate` canvas
    notes
        .engine
        .command("notes.settings.set", json!({ "writePolicy": "confirm" }))
        .await
        .unwrap();
    let mcp_staged = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "sessionId": "s-confirm-c",
            "arguments": {
                "action": "create_canvas",
                "args": {
                    "title": "Staged Board",
                    "nodes": [{ "id": "st-1", "type": "text", "text": "Staged content" }]
                }
            }
        }),
    )
    .await
    .unwrap();
    let staged_json: Value =
        serde_json::from_str(mcp_staged["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(staged_json["status"], "pending_confirmation");
    let staged_path = staged_json["path"].as_str().unwrap().to_string();
    let mcp_get_staged = crate::mcp::handle_client_mcp(
        &notes.engine,
        "local",
        json!({
            "tool": "notes_call",
            "sessionId": "s-confirm-c",
            "arguments": { "action": "get_canvas", "args": { "path": staged_path } }
        }),
    )
    .await
    .unwrap();
    assert_ne!(mcp_get_staged["isError"], true);
    let get_staged_json: Value =
        serde_json::from_str(mcp_get_staged["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(get_staged_json["nodeCount"], 1);
}
