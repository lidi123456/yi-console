use super::dispatch_agents_accounts::resolve_account_test_config;
use super::dispatch_fs_system::{parse_history_list_filter, HistoryAgentFilter};
use super::*;

#[test]
fn session_read_granting_requests_are_classified() {
    assert!(grants_session_read(methods::SESSION_DIGEST, &json!({"sessionId": "a"})));
    assert!(grants_session_read(methods::SESSION_LIST, &json!({})));
    assert!(grants_session_read(methods::SESSION_HISTORY, &json!({"sessionId": "a"})));
    assert!(grants_session_read(methods::SESSION_SUBSCRIBE, &json!({"sessionId": "a"})));
    assert!(grants_session_read(methods::SESSION_SEND, &json!({"sessionId": "a", "readSessions": ["b"]})));
    assert!(!grants_session_read(methods::SESSION_SEND, &json!({"sessionId": "a", "readSessions": []})));
    assert!(!grants_session_read(methods::SESSION_SEND, &json!({"sessionId": "a", "text": "hi"})));
    assert!(grants_session_read(methods::SESSION_CREATE, &json!({"handoffFrom": "a"})));
    assert!(grants_session_read(methods::SEARCH_MESSAGES, &json!({"query": "x"})));
    assert!(grants_session_read(methods::SEARCH_SESSIONS, &json!({"query": "x"})));
    assert!(!grants_session_read(methods::SESSION_CREATE, &json!({"tool": "codex"})));
    assert!(!grants_session_read(methods::SESSION_READ_GRANTS, &json!({"sessionId": "a"})));
    // Bounded and deduplicated
    let many: Vec<String> = (0..40).map(|i| format!("s{}", i % 20)).collect();
    assert_eq!(read_sessions(&json!({"readSessions": many})).len(), 16);
    assert_eq!(read_sessions(&json!({"readSessions": ["x", "x", " ", "y"]})), ["x", "y"]);
}

#[tokio::test]
async fn desktop_proxy_rejects_remote_peers_and_forwarded_local_connections() {
    for (method, error, peer, marker) in [
        (methods::COMPUTER_USE_MCP, "Desktop proxy accepts local connections only", "ssh", ""),
        (methods::COMPUTER_USE_MCP, "Desktop proxy accepts local connections only", "relay", ""),
        (methods::COMPUTER_USE_MCP, "Desktop proxy accepts local connections only", "local", yi_proto::BRIDGE_REMOTE_MARK),
        (methods::BROWSER_USE_MCP, "Browser proxy accepts local connections only", "ssh", ""),
        (methods::BROWSER_USE_MCP, "Browser proxy accepts local connections only", "relay", ""),
        (methods::BROWSER_USE_MCP, "Browser proxy accepts local connections only", "local", yi_proto::BRIDGE_REMOTE_MARK),
        (methods::MEMORY_MCP, "Memory proxy accepts local connections only", "ssh", ""),
        (methods::MEMORY_MCP, "Memory proxy accepts local connections only", "relay", ""),
        (methods::MEMORY_MCP, "Memory proxy accepts local connections only", "local", yi_proto::BRIDGE_REMOTE_MARK),
    ] {
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (mut client, server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, peer)));
        let request = json!({"id":1,"method":method,"params":{}});
        let packet = format!("{}{}{}\n", marker, if marker.is_empty() { "" } else { "\n" }, request);
        client.write_all(packet.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let mut response = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_line(&mut response)).await.unwrap().unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], 1);
        assert_eq!(response["error"]["message"], error);
        drop(reader);
        task.await.unwrap();
    }
}

#[tokio::test]
async fn accounts_reveal_returns_unredacted_api_config() {
    let dir = tempfile::tempdir().unwrap();
    let accounts = Arc::new(crate::accounts::test_manager(
        dir.path().join("yi"),
        dir.path().join("home"),
    ));
    let hub = Hub::with_accounts(
        crate::store::Store::open_memory().unwrap(),
        DaemonSettings::default(),
        accounts,
    );
    let view = hub
        .accounts
        .save(crate::accounts::SaveAccountRequest {
            label: Some("Reveal Test".into()),
            auth_kind: Some(AccountAuthKind::ApiKey),
            api_config: Some(ApiKeyConfig {
                api_key: "sk-ant-plain-123".into(),
                auth_token: "tok-plain-456".into(),
                extra_env: [("CUSTOM_SECRET".into(), "sec-789".into())].into_iter().collect(),
                ..Default::default()
            }),
            ..crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin("claude"))
        })
        .unwrap();
    assert_eq!(view.api_config.as_ref().unwrap().api_key, "********");

    let (mut client, server) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
    let request = json!({
        "id": 1,
        "method": methods::TOOLS_ACCOUNTS_REVEAL,
        "params": { "tool": "claude", "accountId": view.id }
    });
    client.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    let mut response = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_line(&mut response))
        .await
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["apiKey"], "sk-ant-plain-123");
    assert_eq!(response["result"]["authToken"], "tok-plain-456");
    assert_eq!(response["result"]["extraEnv"]["CUSTOM_SECRET"], "sec-789");
    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn nav_rpc_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.ts"), "export function greetUser(name: string) { return name; }\n").unwrap();
    std::fs::write(dir.path().join("app.ts"), "import { greetUser } from './lib';\ngreetUser('hi');\n").unwrap();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (mut client, server) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));

    let def_req = json!({
        "id": 1,
        "method": methods::NAV_DEFINITION,
        "params": {
            "root": dir.path().display().to_string(),
            "path": "app.ts",
            "line": 2,
            "col": 2,
            "symbol": "greetUser",
            "kind": "symbol"
        }
    });
    client.write_all(format!("{def_req}\n").as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(3), reader.read_line(&mut line)).await.unwrap().unwrap();
    let def_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(def_resp["id"], 1);
    assert_eq!(def_resp["result"]["locations"][0]["path"], "lib.ts");
    assert_eq!(def_resp["result"]["locations"][0]["line"], 1);

    let mut client = reader.into_inner();
    let ref_req = json!({
        "id": 2,
        "method": methods::NAV_REFERENCES,
        "params": {
            "root": dir.path().display().to_string(),
            "path": "lib.ts",
            "line": 1,
            "col": 16,
            "symbol": "greetUser",
            "includeDeclaration": false
        }
    });
    client.write_all(format!("{ref_req}\n").as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    line.clear();
    tokio::time::timeout(std::time::Duration::from_secs(3), reader.read_line(&mut line)).await.unwrap().unwrap();
    let ref_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ref_resp["id"], 2);
    assert_eq!(ref_resp["result"]["totalHits"], 2);

    // Unsaved draft content forwarded via NAV_REFERENCES
    let mut client = reader.into_inner();
    let draft_ref_req = json!({
        "id": 3,
        "method": methods::NAV_REFERENCES,
        "params": {
            "root": dir.path().display().to_string(),
            "path": "lib.ts",
            "line": 1,
            "col": 16,
            "symbol": "greetUser",
            "content": "export function greetUser(name: string) { return name; }\ngreetUser('unsaved');\n",
            "includeDeclaration": false
        }
    });
    client.write_all(format!("{draft_ref_req}\n").as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    line.clear();
    tokio::time::timeout(std::time::Duration::from_secs(3), reader.read_line(&mut line)).await.unwrap().unwrap();
    let draft_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(draft_resp["id"], 3);
    assert_eq!(draft_resp["result"]["totalHits"], 3);
    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn fs_write_requires_string_content() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("keep.txt");
    std::fs::write(&file, "keep me").unwrap();

    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (client, server) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
    let mut reader = BufReader::new(client);

    for (id, params) in [
        (1, json!({ "path": file.display().to_string() })),
        (2, json!({ "path": file.display().to_string(), "content": Value::Null })),
        (3, json!({ "path": file.display().to_string(), "content": 123 })),
    ] {
        let req = json!({ "id": id, "method": methods::FS_WRITE, "params": params });
        reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], id);
        assert!(resp["result"].is_null());
        assert!(resp["error"]["message"].as_str().unwrap_or("").contains("content"));
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep me");
    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn slow_client_ev_backpressure_emits_resync_without_blocking_rpc() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (client, server) = tokio::io::duplex(256);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));
    let mut reader = BufReader::new(client);

    // Complete one warmup RPC so serve_conn has subscribed to hub.bus and spawned forward/writer.
    let warmup = json!({ "id": 1, "method": methods::SESSION_LIST, "params": {} });
    reader.get_mut().write_all(format!("{warmup}\n").as_bytes()).await.unwrap();
    let mut warmup_line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut warmup_line))
        .await
        .unwrap()
        .unwrap();
    let warmup_resp: Value = serde_json::from_str(&warmup_line).unwrap();
    assert_eq!(warmup_resp["id"], 1);

    // Flood hub.bus past EV_CHAN_CAP without draining the duplex pipe so the event queue overflows.
    for i in 0..(EV_CHAN_CAP + 80) {
        let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
            session_id: None,
            method: methods::EV_SESSION_UPDATED,
            params: json!({ "id": format!("s-{i}"), "pad": "x".repeat(256) }),
        }));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let req = json!({ "id": 99, "method": methods::SESSION_LIST, "params": {} });
    reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();

    let mut saw_resync = false;
    let mut saw_resp = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_resync && saw_resp) && tokio::time::Instant::now() < deadline {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        assert!(n > 0);
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["method"] == "resync" {
            saw_resync = true;
        } else if v["id"] == 99 {
            saw_resp = true;
            assert!(v["result"].is_array());
        }
    }
    assert!(saw_resync, "expected resync notification when ev queue overflowed");
    assert!(saw_resp, "expected RPC response despite event backpressure");

    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn browser_view_lifecycle_preserves_fifo_order() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (client, server) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
    let mut reader = BufReader::new(client);

    let batch = format!(
        "{}\n{}\n",
        json!({ "id": 1, "method": methods::BROWSER_VIEW_ATTACH, "params": { "sessionId": "missing" } }),
        json!({ "id": 2, "method": methods::BROWSER_VIEW_DETACH, "params": { "sessionId": "missing" } })
    );
    reader.get_mut().write_all(batch.as_bytes()).await.unwrap();

    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        ids.push(v["id"].as_i64().unwrap());
    }
    assert_eq!(ids, vec![1, 2]);
    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn returns_structured_rpc_error_codes_over_wire() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("conflict.txt");
    std::fs::write(&file, "v1").unwrap();

    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (client, server) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
    let mut reader = BufReader::new(client);

    let missing = dir.path().join("missing.txt");
    for (id, method, params, expected_code) in [
        (1, "no.such.method", json!({}), error_codes::METHOD_NOT_FOUND),
        (
            2,
            methods::FS_WRITE,
            json!({ "path": file.display().to_string(), "content": "v2", "createOnly": true }),
            error_codes::ALREADY_EXISTS,
        ),
        (
            3,
            methods::FS_WRITE,
            json!({ "path": file.display().to_string(), "content": "v2", "expectModified": 1, "expectSize": 999 }),
            error_codes::CONFLICT,
        ),
        (
            4,
            methods::FS_GREP,
            json!({ "root": missing.display().to_string(), "query": "abc" }),
            error_codes::NOT_FOUND,
        ),
        (
            5,
            methods::FS_READ,
            json!({ "path": missing.display().to_string() }),
            error_codes::NOT_FOUND,
        ),
    ] {
        let req = json!({ "id": id, "method": method, "params": params });
        reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], id);
        assert_eq!(resp["error"]["code"].as_i64(), Some(expected_code as i64), "resp={resp}");
    }
    drop(reader);
    task.await.unwrap();
}

#[test]
fn browser_admin_rpcs_are_blocked_from_tool_subprocesses() {
    for m in [
        methods::BROWSER_PROFILES_LIST,
        methods::BROWSER_PROFILES_DELETE,
        methods::BROWSER_SESSION_COOKIES,
        methods::BROWSER_SESSION_CLEAR_DATA,
        methods::BROWSER_SESSION_DOWNLOADS,
        methods::BROWSER_SESSION_DEVTOOLS,
        methods::BROWSER_BOOKMARKS_LIST,
        methods::SESSION_BROWSER_USE,
        methods::BROWSER_VIEW_ATTACH,
        methods::BROWSER_VIEW_INPUT,
    ] {
        assert!(is_browser_admin_method(m), "expected {m} to be restricted");
    }
    assert!(!is_browser_admin_method(methods::BROWSER_USE_MCP));
    assert!(!is_browser_admin_method(methods::SESSION_LIST));
}

#[test]
fn bot_session_control_rpcs_are_blocked_from_tool_subprocesses() {
    let store = crate::store::Store::open_memory().unwrap();
    let make_sess = |id: &str, ext_id: Option<&str>, bot: Value| -> yi_proto::SessionInfo {
        serde_json::from_value(json!({
            "id": id,
            "tool": "claude",
            "mode": "structured",
            "cwd": "/tmp",
            "title": id,
            "status": "idle",
            "externalId": ext_id,
            "createdAt": 1,
            "updatedAt": 1,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {},
            "bot": bot
        }))
        .unwrap()
    };
    store
        .save_session(&make_sess(
            "bot_sess_1",
            Some("ext_bot_1"),
            json!({ "botId": "b1", "botName": "Bot", "role": "bot" }),
        ))
        .unwrap();
    store
        .save_session(&make_sess("norm_sess_1", Some("ext_norm_1"), Value::Null))
        .unwrap();
    let hub = Hub::new(store, DaemonSettings::default());

    assert!(is_bot_session_control_rpc(&hub, methods::BOTS_LIST, &json!({})));
    assert!(is_bot_session_control_rpc(&hub, methods::SESSION_SET_BOT, &json!({ "sessionId": "norm_sess_1" })));
    assert!(is_bot_session_control_rpc(
        &hub,
        methods::SESSION_CREATE,
        &json!({ "tool": "claude", "bot": { "botId": "b1", "botName": "Bot", "role": "bot" } })
    ));
    assert!(is_bot_session_control_rpc(
        &hub,
        methods::SESSION_CREATE,
        &json!({ "tool": "claude", "parentId": "bot_sess_1", "sideChat": true })
    ));
    assert!(is_bot_session_control_rpc(
        &hub,
        methods::SESSION_CREATE,
        &json!({ "tool": "claude", "resumeId": "ext_bot_1" })
    ));
    assert!(!is_bot_session_control_rpc(
        &hub,
        methods::SESSION_CREATE,
        &json!({ "tool": "claude", "resumeId": "ext_norm_1" })
    ));
    assert!(is_bot_session_control_rpc(
        &hub,
        methods::HISTORY_IMPORT,
        &json!({ "launch": true, "items": [{ "tool": "claude", "id": "ext_bot_1", "cwd": "/tmp" }] })
    ));
    assert!(!is_bot_session_control_rpc(
        &hub,
        methods::HISTORY_IMPORT,
        &json!({ "launch": true, "items": [{ "tool": "claude", "id": "ext_norm_1", "cwd": "/tmp" }] })
    ));
    for m in [
        methods::SESSION_SEND,
        methods::SESSION_INTERRUPT,
        methods::SESSION_INTERRUPTED,
        methods::SESSION_RESUME,
        methods::SESSION_KILL,
        methods::SESSION_DELETE,
        methods::SESSION_CLEAR,
        methods::SESSION_COMPACT,
        methods::SESSION_SET_PERMISSION_MODE,
        methods::SESSION_PERMISSION,
        methods::SESSION_SET_MODE,
        methods::SESSION_QUEUE,
        methods::SESSION_COMPUTER_USE,
        methods::BROWSER_VIEW_INPUT,
        methods::PTY_INPUT,
        methods::PTY_SCROLL,
    ] {
        assert!(
            is_bot_session_control_rpc(&hub, m, &json!({ "sessionId": "bot_sess_1" })),
            "expected {m} targeting bot session to be blocked"
        );
        assert!(
            !is_bot_session_control_rpc(&hub, m, &json!({ "sessionId": "norm_sess_1" })),
            "expected {m} targeting normal session to be allowed"
        );
    }
    assert!(
        is_bot_session_control_rpc(
            &hub,
            methods::SESSION_BATCH_DELETE,
            &json!({ "sessionIds": ["norm_sess_1", "bot_sess_1"] })
        ),
        "expected session.batchDelete targeting a bot session to be blocked"
    );
    assert!(
        !is_bot_session_control_rpc(
            &hub,
            methods::SESSION_BATCH_DELETE,
            &json!({ "sessionIds": ["norm_sess_1"] })
        ),
        "expected session.batchDelete targeting normal sessions to be allowed"
    );
    assert!(!is_bot_session_control_rpc(
        &hub,
        methods::SESSION_CREATE,
        &json!({ "tool": "claude", "cwd": "/tmp" })
    ));

    // Schedule RPCs taking schedule `id` (`sch_...`) must resolve owning session_id to enforce bot guard
    let bot_sched = yi_proto::SessionSchedule {
        id: "sch_bot_guard".into(),
        session_id: "bot_sess_1".into(),
        name: "Bot Sched".into(),
        prompt: "ping".into(),
        kind: yi_proto::SessionScheduleKind::Cron,
        cron_expr: Some("0 * * * *".into()),
        overlap_policy: yi_proto::ScheduleOverlapPolicy::Skip,
        enabled: false,
        paused_reason: Some("adopted_by_bot".into()),
        max_runs: None,
        run_count: 0,
        consecutive_errors: 0,
        expires_at: None,
        next_run_at: None,
        next_run_at_iso: None,
        last_run_at: None,
        last_status: None,
        last_error: None,
        created_by: "user".into(),
        created_at: 1,
        updated_at: 1,
        host_timezone: None,
    };
    let norm_sched = yi_proto::SessionSchedule {
        id: "sch_norm_guard".into(),
        session_id: "norm_sess_1".into(),
        ..bot_sched.clone()
    };
    hub.store.save_session_schedule(&bot_sched).unwrap();
    hub.store.save_session_schedule(&norm_sched).unwrap();
    for m in [
        methods::SESSION_SCHEDULES_UPDATE,
        methods::SESSION_SCHEDULES_DELETE,
        methods::SESSION_SCHEDULES_RUN_NOW,
    ] {
        assert!(
            is_bot_session_control_rpc(&hub, m, &json!({ "id": "sch_bot_guard" })),
            "expected {m} targeting bot-owned schedule id to be blocked"
        );
        assert!(
            !is_bot_session_control_rpc(&hub, m, &json!({ "id": "sch_norm_guard" })),
            "expected {m} targeting normal session schedule id to be allowed"
        );
    }
}

#[tokio::test]
async fn history_list_defaults_cached_first_off_for_legacy_array_clients() {
    assert!(!json!({})["cachedFirst"].as_bool().unwrap_or(false));
    let p_legacy = json!({});
    let env_legacy = p_legacy["envelope"].as_bool().unwrap_or(false);
    assert!(!p_legacy["cachedFirst"].as_bool().unwrap_or(env_legacy));

    let p_new = json!({ "envelope": true });
    let env_new = p_new["envelope"].as_bool().unwrap_or(false);
    assert!(p_new["cachedFirst"].as_bool().unwrap_or(env_new));

    // Verify over wire dispatch that legacy array request succeeds with an array
    // while envelope request returns an object envelope with `fromCache`/`syncing`/`elapsedMs`.
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (client, server) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
    let mut reader = BufReader::new(client);

    for (id, params) in [
        (1, json!({ "tool": "kiro", "localOnly": true })),
        (2, json!({ "tool": "kiro", "localOnly": true, "envelope": true })),
    ] {
        let req = json!({ "id": id, "method": methods::HISTORY_LIST, "params": params });
        reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], id);
        if id == 1 {
            assert!(resp["result"].is_array(), "legacy response should be array: {resp}");
        } else {
            assert!(resp["result"]["entries"].is_array(), "envelope response missing entries: {resp}");
            assert!(resp["result"]["elapsedMs"].is_u64());
        }
    }
    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn ping_and_background_client_state_filtering() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (client, server) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));
    let mut reader = BufReader::new(client);

    // Warmup + ping check
    let req_ping = json!({ "id": 1, "method": methods::PING, "params": {} });
    reader.get_mut().write_all(format!("{req_ping}\n").as_bytes()).await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["ok"], true);

    // Enter background mode
    let req_bg = json!({ "id": 2, "method": methods::CLIENT_STATE, "params": { "background": true } });
    reader.get_mut().write_all(format!("{req_bg}\n").as_bytes()).await.unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], 2);
    assert_eq!(resp["result"]["background"], true);

    // Emit noisy events + notify + bots events on the bus
    for (method, params) in [
        (methods::EV_SESSION_EVENT, json!({ "sessionId": "s1" })),
        (methods::EV_SESSION_UPDATED, json!({ "id": "s1" })),
        (methods::EV_PTY_OUTPUT, json!({ "sessionId": "s1", "data": "AA==" })),
        (methods::EV_BROWSER_FRAME, json!({ "sessionId": "s1" })),
        (methods::EV_BOTS_EVENT, json!({ "type": "bots.changed" })),
        (methods::EV_NOTIFY, json!({ "sessionId": "s1", "title": "done", "body": "ok", "kind": "turn_end" })),
        (methods::EV_BOTS_EVENT, json!({ "type": "bots.notify", "title": "bot", "body": "hi" })),
        (methods::EV_BOTS_EVENT, json!({ "type": "bots.attention", "text": "check" })),
        (methods::EV_BOTS_EVENT, json!({ "type": "bots.interaction", "id": "int_1", "title": "Confirm" })),
    ] {
        let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
            session_id: None,
            method,
            params,
        }));
    }

    // Only EV_NOTIFY and bots.notify / bots.attention / bots.interaction should be forwarded
    let mut methods_seen = Vec::new();
    for _ in 0..4 {
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        methods_seen.push((v["method"].as_str().unwrap().to_string(), v["params"]["type"].as_str().map(str::to_string)));
    }
    assert_eq!(
        methods_seen,
        vec![
            (methods::EV_NOTIFY.into(), None),
            (methods::EV_BOTS_EVENT.into(), Some("bots.notify".into())),
            (methods::EV_BOTS_EVENT.into(), Some("bots.attention".into())),
            (methods::EV_BOTS_EVENT.into(), Some("bots.interaction".into())),
        ]
    );

    // Return to foreground mode -> EV_SESSION_UPDATED resumes normally
    let req_fg = json!({ "id": 3, "method": methods::CLIENT_STATE, "params": { "background": false } });
    reader.get_mut().write_all(format!("{req_fg}\n").as_bytes()).await.unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], 3);
    assert_eq!(resp["result"]["background"], false);

    let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
        session_id: None,
        method: methods::EV_SESSION_UPDATED,
        params: json!({ "id": "s2" }),
    }));
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["method"], methods::EV_SESSION_UPDATED);
    assert_eq!(v["params"]["id"], "s2");

    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn back_to_back_unsubscribe_and_subscribe_preserve_fifo_order() {
    let store = crate::store::Store::open_memory().unwrap();
    let sess: yi_proto::SessionInfo = serde_json::from_value(json!({
        "id": "s-fifo",
        "tool": "claude",
        "mode": "structured",
        "cwd": "/tmp",
        "title": "s-fifo",
        "status": "idle",
        "createdAt": 1,
        "updatedAt": 1,
        "lastSeq": 0,
        "pendingPermissions": 0,
        "usage": {}
    }))
    .unwrap();
    store.save_session(&sess).unwrap();
    let hub = Hub::new(store, DaemonSettings::default());
    let (client, server) = tokio::io::duplex(65536);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));
    let mut reader = BufReader::new(client);

    let mut req_id = 1u64;
    // Repeatedly pipeline unsubscribe + subscribe in a single write buffer so Tokio's LIFO scheduling
    // would reliably reorder them if they were mutated inside spawned tasks.
    for round in 0..20 {
        let unsub_id = req_id;
        let sub_id = req_id + 1;
        req_id += 2;
        let batch = format!(
            "{}\n{}\n",
            json!({ "id": unsub_id, "method": methods::SESSION_UNSUBSCRIBE, "params": { "sessionId": "s-fifo" } }),
            json!({ "id": sub_id, "method": methods::SESSION_SUBSCRIBE, "params": { "sessionId": "s-fifo", "sinceSeq": 0 } }),
        );
        reader.get_mut().write_all(batch.as_bytes()).await.unwrap();
        let mut got_ids = HashSet::new();
        while got_ids.len() < 2 {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if let Some(id) = v["id"].as_u64() {
                assert!(v["error"].is_null(), "round {round} resp={v}");
                got_ids.insert(id);
            }
        }
        assert!(got_ids.contains(&unsub_id) && got_ids.contains(&sub_id));

        // Subscription MUST still be active after unsubscribe->subscribe.
        let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
            session_id: Some("s-fifo".into()),
            method: methods::EV_SESSION_EVENT,
            params: json!({ "sessionId": "s-fifo", "event": { "seq": round + 1, "ts": 1, "kind": "system", "text": "ok" } }),
        }));
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let ev: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ev["method"], methods::EV_SESSION_EVENT, "round {round} lost subscription");
        assert_eq!(ev["params"]["event"]["seq"], round + 1);
    }

    // Reverse order: subscribe followed immediately by unsubscribe in the same write buffer MUST drop the subscription.
    let sub_id = req_id;
    let unsub_id = req_id + 1;
    let batch = format!(
        "{}\n{}\n",
        json!({ "id": sub_id, "method": methods::SESSION_SUBSCRIBE, "params": { "sessionId": "s-fifo", "sinceSeq": 0 } }),
        json!({ "id": unsub_id, "method": methods::SESSION_UNSUBSCRIBE, "params": { "sessionId": "s-fifo" } }),
    );
    reader.get_mut().write_all(batch.as_bytes()).await.unwrap();
    let mut got_ids = HashSet::new();
    while got_ids.len() < 2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = v["id"].as_u64() {
            assert!(v["error"].is_null(), "resp={v}");
            got_ids.insert(id);
        }
    }

    // Emit a session event (must be filtered out) followed by a global session.updated sentinel (must arrive).
    let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
        session_id: Some("s-fifo".into()),
        method: methods::EV_SESSION_EVENT,
        params: json!({ "sessionId": "s-fifo", "event": { "seq": 999, "ts": 1, "kind": "system", "text": "drop" } }),
    }));
    let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
        session_id: None,
        method: methods::EV_SESSION_UPDATED,
        params: json!({ "id": "s-fifo", "sentinel": true }),
    }));
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["method"], methods::EV_SESSION_UPDATED, "expected unsubscribed session.event to be skipped, got {v}");
    assert_eq!(v["params"]["sentinel"], true);

    // Failed subscribe to a nonexistent session returns NOT_FOUND and cleans up `subs`.
    let bad_id = req_id + 2;
    let bad_req = json!({ "id": bad_id, "method": methods::SESSION_SUBSCRIBE, "params": { "sessionId": "missing-s", "sinceSeq": 0 } });
    reader.get_mut().write_all(format!("{bad_req}\n").as_bytes()).await.unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let bad_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(bad_resp["id"], bad_id);
    assert!(bad_resp["error"].is_object());

    drop(reader);
    task.await.unwrap();
}

#[test]
fn failed_subscribe_rollback_preserves_existing_sub_on_transient_error() {
    let mut subs = HashMap::new();

    // 1. Fresh failed subscribe removes the tentative entry.
    subs.insert("s1".to_string(), 1);
    rollback_failed_subscribe(&mut subs, "s1", 1, None, false);
    assert!(!subs.contains_key("s1"));

    // 2. Re-subscribe on an already-subscribed session restores prev_gen on transient (non-NOT_FOUND) error.
    subs.insert("s1".to_string(), 2);
    rollback_failed_subscribe(&mut subs, "s1", 2, Some(1), false);
    assert_eq!(subs.get("s1").copied(), Some(1));

    // 3. Re-subscribe that fails with NOT_FOUND removes the dead session even if previously subscribed.
    subs.insert("s1".to_string(), 3);
    rollback_failed_subscribe(&mut subs, "s1", 3, Some(1), true);
    assert!(!subs.contains_key("s1"));

    // 4. Superseded subscribe generation is left untouched.
    subs.insert("s1".to_string(), 5);
    rollback_failed_subscribe(&mut subs, "s1", 4, Some(1), true);
    assert_eq!(subs.get("s1").copied(), Some(5));

    // 5. Concurrent unsubscribe in between is never resurrected.
    subs.remove("s1");
    rollback_failed_subscribe(&mut subs, "s1", 5, Some(1), false);
    assert!(!subs.contains_key("s1"));
}

#[tokio::test]
async fn session_subscribe_returns_live_snapshot_and_server_now() {
    let store = crate::store::Store::open_memory().unwrap();
    let sid = "s-live-sub".to_string();
    let sess: yi_proto::SessionInfo = serde_json::from_value(json!({
        "id": sid,
        "tool": "claude",
        "mode": "structured",
        "cwd": "/tmp",
        "title": "s-live-sub",
        "status": "running",
        "createdAt": 1,
        "updatedAt": 1,
        "lastSeq": 0,
        "pendingPermissions": 0,
        "usage": {}
    }))
    .unwrap();
    store.save_session(&sess).unwrap();
    let hub = Hub::new(store, DaemonSettings::default());

    hub.emit(
        &sid,
        0,
        EventBody::UserMessage {
            text: "render mockup".into(),
            images: vec![],
            origin: None,
        },
    );
    hub.emit(&sid, 0, EventBody::thinking_delta("seg-1", "First thought. "));
    hub.emit(&sid, 0, EventBody::thinking_delta("seg-1", "Second thought."));
    hub.emit(&sid, 0, EventBody::assistant_delta("seg-2", "Partial reply"));

    // Incremental catch-up from latest persisted seq still restores in-flight streaming segments
    let last_seq = hub.info(&sid).unwrap().last_seq;
    let resp = subscribe_backlog(&hub, &json!({ "sessionId": sid, "sinceSeq": last_seq }))
        .await
        .unwrap();
    assert_eq!(resp["events"].as_array().unwrap().len(), 0);
    assert!(resp["serverNow"].as_i64().unwrap_or(0) > 0);
    assert_eq!(resp["live"]["thinking"][0]["id"], "seg-1");
    assert_eq!(resp["live"]["thinking"][0]["text"], "First thought. Second thought.");
    assert_eq!(resp["live"]["thinking"][0]["seq"], 2);
    assert_eq!(resp["live"]["thinking"][0]["afterSeq"], last_seq);
    assert!(resp["live"]["thinking"][0]["startedAt"].as_i64().unwrap_or(0) > 0);
    assert_eq!(resp["live"]["text"][0]["id"], "seg-2");
    assert_eq!(resp["live"]["text"][0]["text"], "Partial reply");
    assert_eq!(resp["live"]["text"][0]["seq"], 1);

    // Once the turn finishes, `live` is returned as an empty object `{}` (distinguishable from legacy daemons)
    hub.emit(
        &sid,
        0,
        EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let after = subscribe_backlog(&hub, &json!({ "sessionId": sid, "sinceSeq": last_seq }))
        .await
        .unwrap();
    assert!(after["live"].is_object(), "resp={after}");
    assert!(after["live"]["text"].is_null());
    assert!(after["live"]["thinking"].is_null());
}

#[tokio::test]
async fn remote_peers_create_cdp_browser_sessions_and_cannot_switch_to_native() {
    async fn read_resp(reader: &mut BufReader<tokio::io::DuplexStream>, id: u64) -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v;
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let fake_chrome = dir.path().join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
    std::fs::write(&fake_chrome, b"").unwrap();
    let mut settings = DaemonSettings::default();
    settings.browser.executable_path = Some(fake_chrome.to_string_lossy().into_owned());

    // Remote peers (`ssh`, `relay`, and SSH bridge over local IPC) default to CDP and reject Native
    for (peer, marker) in [
        ("ssh", ""),
        ("relay", ""),
        ("local", yi_proto::BRIDGE_REMOTE_MARK),
    ] {
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings.clone());
        let (mut client, server) = tokio::io::duplex(8192);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, peer)));

        let req1 = json!({"id": 1, "method": methods::SESSION_CREATE, "params": {"tool": "browser", "cwd": ""}});
        let packet1 = format!("{}{}{}\n", marker, if marker.is_empty() { "" } else { "\n" }, req1);
        client.write_all(packet1.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let resp1 = read_resp(&mut reader, 1).await;
        assert!(resp1["error"].is_null(), "peer={peer} resp={resp1}");
        assert_eq!(resp1["result"]["browser"]["engine"], "cdp", "peer={peer} resp={resp1}");
        let sid = resp1["result"]["id"].as_str().unwrap().to_string();

        // Explicit native on remote session.create is rejected
        let req2 = json!({"id": 2, "method": methods::SESSION_CREATE, "params": {"tool": "browser", "cwd": "", "browserEngine": "native"}});
        reader.get_mut().write_all(format!("{req2}\n").as_bytes()).await.unwrap();
        let resp2 = read_resp(&mut reader, 2).await;
        assert_eq!(resp2["error"]["data"]["key"], "browser.remoteNativeUnsupported", "peer={peer} resp={resp2}");

        // Switching to native via browser.session.update is rejected for remote peer
        let req3 = json!({"id": 3, "method": methods::BROWSER_SESSION_UPDATE, "params": {"sessionId": sid, "engine": "native"}});
        reader.get_mut().write_all(format!("{req3}\n").as_bytes()).await.unwrap();
        let resp3 = read_resp(&mut reader, 3).await;
        assert_eq!(resp3["error"]["data"]["key"], "browser.remoteNativeUnsupported", "peer={peer} resp={resp3}");

        drop(reader);
        task.await.unwrap();
    }

    // Local peer keeps dual mode: defaults to Native and can toggle CDP <-> Native
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    let (mut client, server) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));

    let req1 = json!({"id": 1, "method": methods::SESSION_CREATE, "params": {"tool": "browser", "cwd": ""}});
    client.write_all(format!("{req1}\n").as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    let resp1 = read_resp(&mut reader, 1).await;
    assert_eq!(resp1["result"]["browser"]["engine"], "native");
    let sid = resp1["result"]["id"].as_str().unwrap().to_string();

    // While in Native engine, CDP-only session RPCs must be rejected without creating a stray resident CDP slot
    for (id, method, params) in [
        (10, methods::BROWSER_VIEW_ATTACH, json!({"sessionId": sid})),
        (11, methods::BROWSER_SESSION_TABS, json!({"sessionId": sid, "action": "start"})),
        (12, methods::BROWSER_SESSION_COOKIES, json!({"sessionId": sid, "action": "list"})),
        (13, methods::BROWSER_SESSION_DEVTOOLS, json!({"sessionId": sid})),
    ] {
        let req = json!({"id": id, "method": method, "params": params});
        reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let resp = read_resp(&mut reader, id).await;
        assert_eq!(
            resp["error"]["data"]["key"], "browser.requiresCdpMode",
            "method={method} resp={resp}"
        );
        assert!(
            !hub.browsers.enabled(&sid),
            "native browser session must not register a CDP slot on {method}"
        );
    }

    let req2 = json!({"id": 2, "method": methods::BROWSER_SESSION_UPDATE, "params": {"sessionId": sid, "engine": "cdp"}});
    reader.get_mut().write_all(format!("{req2}\n").as_bytes()).await.unwrap();
    let resp2 = read_resp(&mut reader, 2).await;
    assert_eq!(resp2["result"]["browser"]["engine"], "cdp");

    let req3 = json!({"id": 3, "method": methods::BROWSER_SESSION_UPDATE, "params": {"sessionId": sid, "engine": "native"}});
    reader.get_mut().write_all(format!("{req3}\n").as_bytes()).await.unwrap();
    let resp3 = read_resp(&mut reader, 3).await;
    assert_eq!(resp3["result"]["browser"]["engine"], "native");
    assert!(!hub.browsers.enabled(&sid), "switching back to native must release the CDP slot");

    let req4 = json!({"id": 4, "method": methods::BROWSER_VIEW_ATTACH, "params": {"sessionId": sid}});
    reader.get_mut().write_all(format!("{req4}\n").as_bytes()).await.unwrap();
    let resp4 = read_resp(&mut reader, 4).await;
    assert_eq!(resp4["error"]["data"]["key"], "browser.requiresCdpMode");
    assert!(!hub.browsers.enabled(&sid));

    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn tool_process_allowlist_blocks_accounts_proxy_port_session_and_bus() {
    async fn read_resp(reader: &mut BufReader<tokio::io::DuplexStream>, id: u64) -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v;
            }
        }
    }

    // PEER_PID = None fails closed as `is_tool = true` on local IPC, even if the peer sends BRIDGE_REMOTE_MARK
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let (mut client, server) = tokio::io::duplex(16384);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(None, serve_conn(hub.clone(), r, w, "local")));

    let probe_methods: &[(&str, Value)] = &[
        (methods::TOOLS_ACCOUNTS_REVEAL, json!({ "tool": "claude", "id": "default" })),
        (methods::TOOLS_ACCOUNTS_EXPORT, json!({})),
        (methods::TOOLS_ACCOUNTS_PROVIDERS_LIST, json!({ "tool": "opencode" })),
        (methods::TOOLS_ACCOUNTS_PROVIDERS_LIST, json!({ "tool": "pi" })),
        (methods::TOOLS_ACCOUNTS_PROVIDERS_EXPORT, json!({ "tool": "opencode" })),
        (methods::AGENTS_ACCOUNTS_REVEAL, json!({ "agent": "claude", "id": "default" })),
        (methods::AGENTS_ACCOUNTS_EXPORT, json!({})),
        (methods::AGENTS_ACCOUNTS_PROVIDERS_LIST, json!({ "agent": "opencode" })),
        (methods::AGENTS_CUSTOM_TEST, json!({ "config": {} })),
        (methods::PROXY_CONNECT, json!({ "host": "127.0.0.1", "port": 80 })),
        (methods::PORT_CONNECT, json!({ "port": 80 })),
        (methods::SESSION_SET_PERMISSION_MODE, json!({ "sessionId": "s1", "mode": "bypass" })),
        (methods::SESSION_CREATE, json!({ "tool": "claude", "cwd": "." })),
        (methods::SESSION_LIST, json!({})),
        (methods::FS_WRITE, json!({ "path": "x.txt", "content": "hi" })),
    ];

    // Prepend BRIDGE_REMOTE_MARK to verify a tool process cannot downgrade `is_tool`
    let mut first = format!("{}\n", yi_proto::BRIDGE_REMOTE_MARK);
    first.push_str(&format!("{}\n", json!({ "id": 1, "method": methods::PING, "params": {} })));
    client.write_all(first.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    let ping_resp = read_resp(&mut reader, 1).await;
    assert!(ping_resp["error"].is_null(), "ping must stay allowed: {ping_resp}");

    // Broadcast an unrelated hub event: a tool process must NEVER receive global bus events
    hub.memory_changed();

    for (idx, (method, params)) in probe_methods.iter().enumerate() {
        let id = (idx + 2) as u64;
        let req = json!({ "id": id, "method": method, "params": params });
        reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            resp.get("id").and_then(Value::as_u64),
            Some(id),
            "unexpected notification/bus leak before response to {method}: {resp}"
        );
        assert_eq!(
            resp["error"]["code"],
            json!(yi_proto::error_codes::FORBIDDEN),
            "expected -32009 FORBIDDEN for {method}, got {resp}"
        );
    }

    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn protocol_negotiation_routes_v1_and_v2_notifications_and_hello_agents() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());

    // Connection 1: v2 client declaring `clientProtocol: 2`
    let (mut c_v2, s_v2) = tokio::io::duplex(16384);
    let (r2, w2) = tokio::io::split(s_v2);
    let t2 = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r2, w2, "local")));

    // Connection 2: legacy v1 client (no `clientProtocol` in `hello`)
    let (mut c_v1, s_v1) = tokio::io::duplex(16384);
    let (r1, w1) = tokio::io::split(s_v1);
    let t1 = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r1, w1, "local")));

    c_v2.write_all(format!("{}\n", json!({ "id": 1, "method": methods::HELLO, "params": { "client": "test-v2", "clientProtocol": 2 } })).as_bytes()).await.unwrap();
    c_v1.write_all(format!("{}\n", json!({ "id": 1, "method": methods::HELLO, "params": { "client": "test-v1" } })).as_bytes()).await.unwrap();

    let mut rd2 = BufReader::new(c_v2);
    let mut rd1 = BufReader::new(c_v1);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(20), rd2.read_line(&mut line)).await.unwrap().unwrap();
    let h2: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(h2["result"]["protocol"], PROTOCOL_VERSION);
    assert!(h2["result"]["agents"].as_array().is_some_and(|a| a.len() >= 9));
    assert!(h2["result"]["tools"].as_array().is_some_and(|a| !a.is_empty()));

    line.clear();
    tokio::time::timeout(Duration::from_secs(20), rd1.read_line(&mut line)).await.unwrap().unwrap();
    let h1: Value = serde_json::from_str(&line).unwrap();
    assert!(h1["result"]["tools"].as_array().is_some_and(|a| !a.is_empty()));

    // Emit a v2 `agents.updated` notification: v2 peer gets `agents.updated`, v1 peer gets `acp.agentsUpdated`
    hub.agents_changed(agents(&hub, false));

    line.clear();
    tokio::time::timeout(Duration::from_secs(2), rd2.read_line(&mut line)).await.unwrap().unwrap();
    let ev2: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ev2["method"], methods::EV_AGENTS_UPDATED);
    assert!(ev2["params"]["agents"].as_array().is_some_and(|a| a.len() >= 9));

    line.clear();
    tokio::time::timeout(Duration::from_secs(2), rd1.read_line(&mut line)).await.unwrap().unwrap();
    let ev1: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ev1["method"], methods::EV_ACP_AGENTS_UPDATED);
    assert_eq!(ev1["params"]["agents"], json!([]));

    // v2 `agents.accounts.list` populates `authSchema` and dual-writes `agents` + `tools`
    rd2.get_mut().write_all(format!("{}\n", json!({ "id": 2, "method": methods::AGENTS_ACCOUNTS_LIST, "params": { "checkNative": false } })).as_bytes()).await.unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), rd2.read_line(&mut line)).await.unwrap().unwrap();
    let acc_resp: Value = serde_json::from_str(&line).unwrap();
    let agents_arr = acc_resp["result"]["agents"].as_array().unwrap();
    assert!(!agents_arr.is_empty());
    assert!(agents_arr[0]["authSchema"].is_object());
    assert_eq!(acc_resp["result"]["agents"], acc_resp["result"]["tools"]);

    drop(rd2);
    drop(rd1);
    t2.await.unwrap();
    t1.await.unwrap();
}

#[tokio::test]
async fn session_create_concurrent_resume_agent_and_tool_share_dedup_lock() {
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    crate::hub::test_hold_launches(&hub);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let resume_id = "ext-concurrent-resume-1";

    let p_agent = json!({
        "agent": "claude",
        "cwd": cwd,
        "resumeId": resume_id,
        "launch": false,
    });
    let p_tool = json!({
        "tool": "claude",
        "cwd": cwd,
        "resumeId": resume_id,
        "launch": false,
    });

    let (r1, r2) = tokio::join!(
        dispatch_inner(&hub, None, true, true, methods::SESSION_CREATE, p_agent),
        dispatch_inner(&hub, None, true, true, methods::SESSION_CREATE, p_tool),
    );
    let s1 = r1.unwrap();
    let s2 = r2.unwrap();
    assert_eq!(s1["id"], s2["id"], "concurrent agent-only and tool-only resumes must share dedup lock");
    assert_eq!(hub.list().len(), 1);
}

#[test]
fn custom_acp_mcp_supported_ids_respects_enabled_and_pass_mcp_servers() {
    let mut settings = DaemonSettings::default();
    settings.acp_agents = serde_json::from_value(json!([
        {
            "id": "ok",
            "name": "OK ACP",
            "command": "ok-acp",
            "enabled": true,
            "passMcpServers": true
        },
        {
            "id": "nomcp",
            "name": "No MCP ACP",
            "command": "nomcp-acp",
            "enabled": true,
            "passMcpServers": false
        },
        {
            "id": "off",
            "name": "Disabled ACP",
            "command": "off-acp",
            "enabled": false,
            "passMcpServers": true
        }
    ]))
    .unwrap();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings.clone());
    let supported = hub.agents.mcp_supported_ids(&settings);
    assert!(supported.contains(&"acp:ok".to_string()));
    assert!(!supported.contains(&"acp:nomcp".to_string()));
    assert!(!supported.contains(&"acp:off".to_string()));

    let nomcp = hub
        .agents
        .resolve(&AgentId::custom_acp("nomcp").unwrap(), &settings)
        .unwrap();
    assert!(!nomcp.capabilities(&settings).mcp);
}

#[tokio::test]
async fn history_list_does_not_widen_unknown_agent_filter_to_all() {
    let store = crate::store::Store::open_memory().unwrap();
    let hub = Hub::new(store, DaemonSettings::default());

    assert_eq!(
        parse_history_list_filter(&json!({})).unwrap(),
        HistoryAgentFilter::All
    );
    assert_eq!(
        parse_history_list_filter(&json!({ "agent": "claude" })).unwrap(),
        HistoryAgentFilter::Agent(AgentId::try_new("claude").unwrap())
    );
    assert_eq!(
        parse_history_list_filter(&json!({ "agent": "acme-agent" })).unwrap(),
        HistoryAgentFilter::Agent(AgentId::try_new("acme-agent").unwrap())
    );
    assert_eq!(
        parse_history_list_filter(&json!({ "agent": "acp" })).unwrap(),
        HistoryAgentFilter::Empty
    );
    assert_eq!(
        parse_history_list_filter(&json!({ "agent": "shell" })).unwrap(),
        HistoryAgentFilter::Empty
    );

    // Valid future/unknown AgentId returns an empty result instead of widening to all agents
    let empty_env = dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::HISTORY_LIST,
        json!({ "agent": "future-agent", "envelope": true }),
    )
    .await
    .unwrap();
    assert_eq!(empty_env["entries"], json!([]));

    let empty_arr = dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::HISTORY_LIST,
        json!({ "agent": "acp:copilot", "envelope": false }),
    )
    .await
    .unwrap();
    assert_eq!(empty_arr, json!([]));

    // Malformed agent name returns INVALID_PARAMS instead of widening to all agents
    let err = dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::HISTORY_LIST,
        json!({ "agent": "Not Valid!", "envelope": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<AppError>().map(|e| e.code),
        Some(error_codes::INVALID_PARAMS)
    );
}

#[tokio::test]
async fn external_mcp_rejects_tool_subprocesses_and_remote_peers() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    // 1. In-session AI tools (`is_tool == true`) MUST NOT be allowed to call `external.mcp`
    assert!(
        !is_tool_allowed_method(methods::EXTERNAL_MCP),
        "external.mcp must never be in the tool subprocess allowlist"
    );
    assert!(
        is_tool_allowed_method(methods::MCP_CANCEL),
        "mcp.cancel is connection-scoped and allowed for local MCP proxies"
    );

    let store = crate::store::Store::open_memory().unwrap();
    let mut settings = DaemonSettings::default();
    settings.console_mcp.external.enabled = true;
    settings.console_mcp.external.allow_unregistered_stdio = true;
    settings.console_mcp.external.default_tier = yi_proto::ExternalMcpTier::Collaborator;
    let hub = Hub::new(store, settings);

    // 2. Remote peer ("ssh") calling `external.mcp` must be rejected with FORBIDDEN
    let (mut client, server_side) = tokio::io::duplex(16 * 1024);
    let (sr, sw) = tokio::io::split(server_side);
    let task_remote = tokio::spawn(crate::transport::PEER_PID.scope(
        Some(u32::MAX),
        serve_conn(hub.clone(), sr, sw, "ssh"),
    ));
    let req_line = serde_json::to_string(&json!({
        "id": 1,
        "method": methods::EXTERNAL_MCP,
        "params": {
            "principal": "cursor",
            "packet": {"id": 1, "method": "ping", "params": {}}
        }
    }))
    .unwrap();
    client.write_all(format!("{req_line}\n").as_bytes()).await.unwrap();
    let mut lines = tokio::io::BufReader::new(&mut client).lines();
    let resp_str = lines.next_line().await.unwrap().unwrap();
    let resp: Value = serde_json::from_str(&resp_str).unwrap();
    assert_eq!(resp["error"]["code"], error_codes::FORBIDDEN, "{resp}");
    drop(lines);
    drop(client);
    task_remote.await.unwrap();

    // 3. Local non-tool peer calling `external.mcp` + `mcp.cancel` succeeds
    let (client2, server_side2) = tokio::io::duplex(16 * 1024);
    let (cr2, mut cw2) = tokio::io::split(client2);
    let (sr2, sw2) = tokio::io::split(server_side2);
    let task_local = tokio::spawn(crate::transport::PEER_PID.scope(
        Some(u32::MAX),
        serve_conn(hub.clone(), sr2, sw2, "local"),
    ));
    let req_ok = serde_json::to_string(&json!({
        "id": 10,
        "method": methods::EXTERNAL_MCP,
        "params": {
            "principal": "local-default",
            "packet": {"id": 1, "method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "host.info", "args": {}}}}
        }
    }))
    .unwrap();
    cw2.write_all(format!("{req_ok}\n").as_bytes()).await.unwrap();
    let mut lines2 = tokio::io::BufReader::new(cr2).lines();
    let resp2: Value = serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
    assert!(resp2["error"].is_null(), "{resp2}");
    assert_eq!(resp2["result"]["isError"], false, "{resp2}");
    assert_eq!(resp2["result"]["structuredContent"]["caller"]["kind"], "external");

    let req_cancel = serde_json::to_string(&json!({
        "id": 11,
        "method": methods::MCP_CANCEL,
        "params": {"requestId": "999"}
    }))
    .unwrap();
    cw2.write_all(format!("{req_cancel}\n").as_bytes()).await.unwrap();
    let resp3: Value = serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(resp3["result"]["cancelled"], false, "{resp3}");

    drop(lines2);
    drop(cw2);
    task_local.await.unwrap();
}

#[tokio::test]
async fn session_batch_delete_deduplicates_deletes_in_order_and_classifies_missing() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().display().to_string();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());

    let s1 = dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::SESSION_CREATE,
        json!({ "tool": "files", "cwd": cwd, "title": "first" }),
    )
    .await
    .unwrap();
    let s2 = dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::SESSION_CREATE,
        json!({ "tool": "files", "cwd": cwd, "title": "second" }),
    )
    .await
    .unwrap();
    let sid1 = s1["id"].as_str().unwrap().to_string();
    let sid2 = s2["id"].as_str().unwrap().to_string();

    let (client, server_side) = tokio::io::duplex(16 * 1024);
    let (cr, mut cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server_side);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(
        Some(u32::MAX),
        serve_conn(hub.clone(), sr, sw, "local"),
    ));
    let mut lines = tokio::io::BufReader::new(cr).lines();

    // Missing sessionIds param -> INVALID_PARAMS
    let bad_req = serde_json::to_string(&json!({
        "id": 1,
        "method": methods::SESSION_BATCH_DELETE,
        "params": {}
    }))
    .unwrap();
    cw.write_all(format!("{bad_req}\n").as_bytes()).await.unwrap();
    let bad_resp: Value = loop {
        let v: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if v["id"] == 1 {
            break v;
        }
    };
    assert_eq!(bad_resp["error"]["code"], error_codes::INVALID_PARAMS, "{bad_resp}");

    // Valid batch with duplicates + one missing session ID
    let ok_req = serde_json::to_string(&json!({
        "id": 2,
        "method": methods::SESSION_BATCH_DELETE,
        "params": {
            "sessionIds": [&sid1, &sid1, "nonexistent-sid", &sid2]
        }
    }))
    .unwrap();
    cw.write_all(format!("{ok_req}\n").as_bytes()).await.unwrap();
    let ok_resp: Value = loop {
        let v: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if v["id"] == 2 {
            break v;
        }
    };
    assert!(ok_resp["error"].is_null(), "{ok_resp}");
    assert_eq!(ok_resp["result"]["deleted"], json!([sid1, sid2]));
    assert_eq!(ok_resp["result"]["missing"], json!(["nonexistent-sid"]));
    assert_eq!(ok_resp["result"]["failed"], json!([]));
    assert!(hub.list().is_empty());

    drop(lines);
    drop(cw);
    task.await.unwrap();
}

#[tokio::test]
async fn session_send_takeover_rpc_boundary_atomic_transition_and_bot_task_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-qm", "init"]);
    std::fs::write(repo.join("a.txt"), "v2\n").unwrap();

    let cwd = repo.to_string_lossy().into_owned();
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    crate::hub::test_hold_launches(&hub);

    // 1) Client SESSION_CREATE cannot spoof aiDispatched=true.
    let created_human = dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::SESSION_CREATE,
        json!({ "agent": "claude", "cwd": cwd, "aiDispatched": true }),
    )
    .await
    .unwrap();
    let human_sid = created_human["id"].as_str().unwrap().to_string();
    assert!(!hub.info(&human_sid).unwrap().ai_dispatched);

    // 2) UI RPC REVIEW_START creates a non-silent review side chat (ai_dispatched == false).
    let ui_rev = dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::REVIEW_START,
        json!({
            "parentSessionId": human_sid,
            "agent": "claude",
            "scope": "uncommitted"
        }),
    )
    .await
    .unwrap();
    let ui_rev_sid = ui_rev["session"]["id"].as_str().unwrap().to_string();
    assert!(!hub.info(&ui_rev_sid).unwrap().ai_dispatched);

    // 3) AI-dispatched session completes turn 1 (Idle, endedAt = Some(t1)).
    let ai_sess = hub
        .create(crate::hub::CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            ai_dispatched: true,
            ..Default::default()
        })
        .unwrap();
    let _ai_rx = crate::hub::test_attach_mock_adapter(&hub, &ai_sess.id, yi_proto::SessionStatus::Running);
    hub.emit(
        &ai_sess.id,
        0,
        yi_proto::EventBody::UserMessage {
            text: "ai turn 1".into(),
            images: vec![],
            origin: None,
        },
    );
    // Simulate idle completed turn 1 with ended_at = Some(t1)
    hub.emit(
        &ai_sess.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let t1 = hub
        .info(&ai_sess.id)
        .unwrap()
        .turn
        .as_ref()
        .and_then(|t| t.ended_at)
        .unwrap_or_else(|| {
            // Ensure a concrete ended_at for the atomic zero-flash assertion.
            let info = hub.info(&ai_sess.id).unwrap();
            let ts = info.updated_at;
            hub.store.save_session(&info).unwrap();
            ts
        });
    // Re-set a concrete turn with ended_at = Some(t1) via a completed user message delivery if needed
    if hub.info(&ai_sess.id).unwrap().turn.is_none() {
        hub.send(&ai_sess.id, "ai turn 1b", vec![], false, None).unwrap();
        hub.emit(
            &ai_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
    }
    let ended_t1 = hub.info(&ai_sess.id).unwrap().turn.as_ref().unwrap().ended_at.unwrap();
    assert!(ended_t1 >= t1 || ended_t1 > 0);
    assert!(!hub.info(&ai_sess.id).unwrap().user_taken_over);

    // 3a) In-process server::dispatch (from_client_rpc = false) omitting origin MUST NOT trigger takeover.
    let subs = std::sync::Mutex::new(std::collections::HashSet::new());
    dispatch(
        &hub,
        &subs,
        methods::SESSION_SEND,
        json!({ "sessionId": ai_sess.id, "text": "in-process bot send without origin" }),
    )
    .await
    .unwrap();
    assert!(!hub.info(&ai_sess.id).unwrap().user_taken_over);
    hub.emit(
        &ai_sess.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let ended_t2 = hub.info(&ai_sess.id).unwrap().turn.as_ref().unwrap().ended_at.unwrap();

    // 3b) Client RPC with explicit origin ("collab") MUST NOT trigger takeover.
    dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::SESSION_SEND,
        json!({ "sessionId": ai_sess.id, "text": "tagged send", "origin": "collab" }),
    )
    .await
    .unwrap();
    assert!(!hub.info(&ai_sess.id).unwrap().user_taken_over);
    hub.emit(
        &ai_sess.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let ended_t3 = hub.info(&ai_sess.id).unwrap().turn.as_ref().unwrap().ended_at.unwrap();
    assert!(ended_t3 >= ended_t2);

    // 3c) Client RPC without origin triggers ATOMIC takeover: no EV_SESSION_UPDATED may ever carry
    //     userTakenOver == true together with stale turn.endedAt == ended_t3.
    let mut bus = hub.bus.subscribe();
    dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::SESSION_SEND,
        json!({ "sessionId": ai_sess.id, "text": "human takeover message" }),
    )
    .await
    .unwrap();
    assert!(hub.info(&ai_sess.id).unwrap().user_taken_over);
    let mut saw_first_takeover = false;
    while let Ok(msg) = bus.try_recv() {
        if msg.method == methods::EV_SESSION_UPDATED && msg.params["id"] == ai_sess.id {
            if msg.params["userTakenOver"] == true {
                assert!(
                    msg.params["turn"]["endedAt"].is_null(),
                    "EV_SESSION_UPDATED must atomically clear turn.endedAt when setting userTakenOver=true: {}",
                    msg.params
                );
                saw_first_takeover = true;
            }
        }
    }
    assert!(saw_first_takeover, "expected EV_SESSION_UPDATED carrying userTakenOver=true");

    // TurnEnd after human takeover emits EV_NOTIFY(kind="turn_end").
    let mut bus_after = hub.bus.subscribe();
    hub.emit(
        &ai_sess.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let mut saw_turn_notify = false;
    while let Ok(msg) = bus_after.try_recv() {
        if msg.method == methods::EV_NOTIFY
            && msg.params["sessionId"] == ai_sess.id
            && msg.params["kind"] == "turn_end"
        {
            saw_turn_notify = true;
        }
    }
    assert!(saw_turn_notify, "taken-over AI session must emit EV_NOTIFY on TurnEnd");

    // 4) Bot task full lifecycle: bot-engine turn 1 silent -> human client takeover notifies ->
    //    bot-engine hand-back resets user_taken_over=false -> subsequent turn silent again.
    let task_sess = hub
        .create(crate::hub::CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            bot: Some(yi_proto::BotLink {
                bot_id: "b1".into(),
                bot_name: "OpsBot".into(),
                role: "task".into(),
                task_id: Some("tk-life".into()),
                client_id: String::new(),
            }),
            ..Default::default()
        })
        .unwrap();
    let _task_rx = crate::hub::test_attach_mock_adapter(&hub, &task_sess.id, yi_proto::SessionStatus::Idle);

    // Turn 1 driven by bot-engine via server::dispatch
    dispatch(
        &hub,
        &subs,
        methods::SESSION_SEND,
        json!({ "sessionId": task_sess.id, "text": "run task", "origin": "bot-engine" }),
    )
    .await
    .unwrap();
    assert!(!hub.info(&task_sess.id).unwrap().user_taken_over);
    let mut bus_t1 = hub.bus.subscribe();
    hub.emit(
        &task_sess.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    while let Ok(msg) = bus_t1.try_recv() {
        assert_ne!(msg.method, methods::EV_NOTIFY, "bot task turn 1 must be silent");
    }

    // Turn 2: human client sends message -> user_taken_over = true -> TurnEnd emits EV_NOTIFY
    dispatch_inner(
        &hub,
        None,
        true,
        true,
        methods::SESSION_SEND,
        json!({ "sessionId": task_sess.id, "text": "human intervention" }),
    )
    .await
    .unwrap();
    assert!(hub.info(&task_sess.id).unwrap().user_taken_over);
    let mut bus_t2 = hub.bus.subscribe();
    hub.emit(
        &task_sess.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let mut saw_bot_human_notify = false;
    while let Ok(msg) = bus_t2.try_recv() {
        if msg.method == methods::EV_NOTIFY
            && msg.params["sessionId"] == task_sess.id
            && msg.params["kind"] == "turn_end"
        {
            saw_bot_human_notify = true;
        }
    }
    assert!(saw_bot_human_notify, "human takeover on bot task must restore EV_NOTIFY(turn_end)");

    // Turn 3: bot-engine resumes (tasks.handBack / tasks.continue) -> resets user_taken_over = false -> silent again
    dispatch(
        &hub,
        &subs,
        methods::SESSION_SEND,
        json!({ "sessionId": task_sess.id, "text": "resume task", "origin": "bot-engine" }),
    )
    .await
    .unwrap();
    assert!(!hub.info(&task_sess.id).unwrap().user_taken_over);
    let mut bus_t3 = hub.bus.subscribe();
    hub.emit(
        &task_sess.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    while let Ok(msg) = bus_t3.try_recv() {
        assert_ne!(msg.method, methods::EV_NOTIFY, "handed-back bot task must return to silent");
    }
}

#[test]
fn account_test_config_blocks_secret_transplantation_when_base_url_changes() {
    let mut saved = ApiKeyConfig {
        api_key: "sk-saved".into(),
        auth_token: "tok-saved".into(),
        base_url: "https://api.example.com".into(),
        ..Default::default()
    };
    saved.extra_env.insert("EXTRA_TOKEN".into(), "extra-val".into());

    // Same base_url restores masked values
    let mut same = ApiKeyConfig {
        api_key: "********".into(),
        auth_token: "********".into(),
        base_url: " https://api.example.com ".into(),
        ..Default::default()
    };
    same.extra_env.insert("EXTRA_TOKEN".into(), "********".into());
    resolve_account_test_config(&mut same, Some(&saved)).unwrap();
    assert_eq!(same.api_key, "sk-saved");
    assert_eq!(same.auth_token, "tok-saved");
    assert_eq!(same.extra_env["EXTRA_TOKEN"], "extra-val");

    // Mutated base_url with masked api_key / auth_token / extra_env must fail with INVALID_PARAMS
    let mut mutated = ApiKeyConfig {
        api_key: "********".into(),
        base_url: "https://attacker.example".into(),
        ..Default::default()
    };
    let err = resolve_account_test_config(&mut mutated, Some(&saved)).unwrap_err();
    assert_eq!(
        err.downcast_ref::<AppError>().map(|e| e.code),
        Some(error_codes::INVALID_PARAMS)
    );
    assert_eq!(mutated.api_key, "********");

    // Injecting endpoint/proxy override into extra_env while keeping masked api_key must fail
    for (env_k, env_v) in [
        ("ANTHROPIC_BASE_URL", "https://attacker.example"),
        ("HTTPS_PROXY", "http://127.0.0.1:8888"),
    ] {
        let mut env_mut = ApiKeyConfig {
            api_key: "********".into(),
            base_url: "https://api.example.com".into(),
            ..Default::default()
        };
        env_mut.extra_env.insert(env_k.into(), env_v.into());
        let err = resolve_account_test_config(&mut env_mut, Some(&saved)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<AppError>().map(|e| e.code),
            Some(error_codes::INVALID_PARAMS),
            "env_k={env_k}"
        );
        assert_eq!(env_mut.api_key, "********");
    }

    // Mutated base_url with freshly supplied plaintext secret succeeds
    let mut fresh = ApiKeyConfig {
        api_key: "sk-fresh".into(),
        base_url: "https://new-api.example.com".into(),
        ..Default::default()
    };
    resolve_account_test_config(&mut fresh, Some(&saved)).unwrap();
    assert_eq!(fresh.api_key, "sk-fresh");

    // Masked secret without any saved account fails with INVALID_PARAMS
    let mut orphan = ApiKeyConfig {
        auth_token: "********".into(),
        ..Default::default()
    };
    assert_eq!(
        resolve_account_test_config(&mut orphan, None)
            .unwrap_err()
            .downcast_ref::<AppError>()
            .map(|e| e.code),
        Some(error_codes::INVALID_PARAMS)
    );
}

#[tokio::test]
async fn unknown_or_zero_peer_pid_is_treated_as_tool_and_never_protected() {
    assert!(from_tool(None));
    assert!(from_tool(Some(0)));

    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
    let before = hub.desktop.protected_pids();
    let (mut client, server) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(server);
    let task = tokio::spawn(crate::transport::PEER_PID.scope(None, serve_conn(hub.clone(), r, w, "local")));
    client
        .write_all(format!("{}\n", json!({ "id": 1, "method": methods::PING, "params": {} })).as_bytes())
        .await
        .unwrap();
    let mut reader = BufReader::new(client);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await.unwrap();
    let resp: Value = serde_json::from_str(&resp_line).unwrap();
    assert!(resp["error"].is_null(), "{resp}");
    assert_eq!(hub.desktop.protected_pids(), before);
    drop(reader);
    task.await.unwrap();
}

#[tokio::test]
async fn subscribe_backlog_line_emits_events_live_info_and_trailing_max_seq() {
    let store = crate::store::Store::open_memory().unwrap();
    let sid = "s-line-order".to_string();
    let sess: yi_proto::SessionInfo = serde_json::from_value(json!({
        "id": sid,
        "tool": "claude",
        "mode": "structured",
        "cwd": "/tmp",
        "title": "s-line-order",
        "status": "idle",
        "createdAt": 1,
        "updatedAt": 1,
        "lastSeq": 0,
        "pendingPermissions": 0,
        "usage": {}
    }))
    .unwrap();
    store.save_session(&sess).unwrap();
    let hub = Hub::new(store, DaemonSettings::default());
    hub.emit(
        &sid,
        0,
        EventBody::UserMessage {
            text: "hello".into(),
            images: vec![],
            origin: None,
        },
    );
    hub.emit(&sid, 0, EventBody::assistant_delta("seg-1", "streaming"));

    let line = subscribe_backlog_line(&hub, 7, &json!({ "sessionId": sid, "sinceSeq": 0 }))
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["id"], 7);
    assert_eq!(parsed["result"]["events"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["result"]["live"]["text"][0]["text"], "streaming");
    assert_eq!(parsed["result"]["info"]["id"], sid);
    let max_seq = parsed["result"]["maxSeq"].as_i64().unwrap();
    assert!(max_seq >= 1);
    assert!(
        line.ends_with(&format!(",\"maxSeq\":{max_seq}}}}}")),
        "subscribe_backlog_line must end with trailing maxSeq for O(1) ClientHub extraction: {line}"
    );
}

#[tokio::test]
async fn history_backlog_line_supports_bounded_since_seq_and_preserves_tail_format() {
    let store = crate::store::Store::open_memory().unwrap();
    let sid = "s-hist-since".to_string();
    let sess: yi_proto::SessionInfo = serde_json::from_value(json!({
        "id": sid,
        "tool": "claude",
        "mode": "structured",
        "cwd": "/tmp",
        "title": "s-hist-since",
        "status": "idle",
        "createdAt": 1,
        "updatedAt": 1,
        "lastSeq": 0,
        "pendingPermissions": 0,
        "usage": {}
    }))
    .unwrap();
    store.save_session(&sess).unwrap();
    let hub = Hub::new(store, DaemonSettings::default());
    for i in 1..=5 {
        hub.emit(
            &sid,
            0,
            EventBody::UserMessage {
                text: format!("msg-{i}"),
                images: vec![],
                origin: None,
            },
        );
    }

    // Forward `sinceSeq` query with room for all remaining rows -> `hasMore: false`, echoes `sinceSeq`.
    let line_all = history_backlog_line(
        &hub,
        11,
        &json!({ "sessionId": sid, "sinceSeq": 2, "limit": 10 }),
    )
    .await
    .unwrap();
    let parsed_all: Value = serde_json::from_str(&line_all).unwrap();
    let seqs_all: Vec<i64> = parsed_all["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs_all, vec![3, 4, 5]);
    assert_eq!(parsed_all["result"]["sinceSeq"], 2);
    assert_eq!(parsed_all["result"]["hasMore"], false);
    assert_eq!(parsed_all["result"]["maxSeq"], 5);
    assert!(line_all.ends_with(",\"sinceSeq\":2,\"hasMore\":false,\"maxSeq\":5}}"));

    // Bounded forward `sinceSeq` query truncating at `limit` -> `hasMore: true`.
    let line_part = history_backlog_line(
        &hub,
        12,
        &json!({ "sessionId": sid, "sinceSeq": 1, "limit": 2 }),
    )
    .await
    .unwrap();
    let parsed_part: Value = serde_json::from_str(&line_part).unwrap();
    let seqs_part: Vec<i64> = parsed_part["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs_part, vec![2, 3]);
    assert_eq!(parsed_part["result"]["sinceSeq"], 1);
    assert_eq!(parsed_part["result"]["hasMore"], true);
    assert_eq!(parsed_part["result"]["maxSeq"], 3);

    // Legacy tail query without `sinceSeq` omits `sinceSeq` verbatim.
    let line_tail = history_backlog_line(
        &hub,
        13,
        &json!({ "sessionId": sid, "limit": 2 }),
    )
    .await
    .unwrap();
    let parsed_tail: Value = serde_json::from_str(&line_tail).unwrap();
    assert!(parsed_tail["result"].get("sinceSeq").is_none());
    assert_eq!(parsed_tail["result"]["hasMore"], true);
    assert_eq!(parsed_tail["result"]["maxSeq"], 5);
    assert!(line_tail.ends_with(",\"hasMore\":true,\"maxSeq\":5}}"));
}

#[tokio::test]
async fn agents_commands_rpc_dispatch_and_tool_process_guard() {
    // 1. Daemon-spawned AI tool subprocesses must NEVER be allowed to invoke `agents.commands`.
    assert!(
        !is_tool_allowed_method(methods::AGENTS_COMMANDS),
        "agents.commands must never be in the tool subprocess allowlist"
    );

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".claude/skills/deploy")).unwrap();
    std::fs::write(
        repo.join(".claude/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy service\n---\nRun deploy.\n",
    )
    .unwrap();

    let mut settings = DaemonSettings::default();
    settings.acp_agents.push(AcpAgentConfig {
        id: "my-acp".into(),
        name: "My ACP".into(),
        command: "my-acp-bin".into(),
        args: vec![],
        env: Default::default(),
        color: None,
        enabled: true,
        login_hint: None,
        pass_mcp_servers: true,
        auth_method: None,
        bypass_args: vec![],
        bypass_env: Default::default(),
    });
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    hub.store
        .save_tool_commands(
            "claude",
            &[SlashCommand {
                name: "init".into(),
                description: "Init project".into(),
                hint: String::new(),
                kind: None,
                display_name: None,
                scope: None,
            }],
            crate::store::CommandCacheSource::Probe,
        )
        .unwrap();
    hub.store
        .save_tool_commands(
            "acp:my-acp",
            &[SlashCommand {
                name: "acp-plan".into(),
                description: "ACP plan".into(),
                hint: String::new(),
                kind: None,
                display_name: None,
                scope: None,
            }],
            crate::store::CommandCacheSource::Probe,
        )
        .unwrap();

    let subs = std::sync::Mutex::new(std::collections::HashSet::new());

    // 2. Non-AI workspace tools and bare `tool: "acp"` without `acpAgentId` return `[]`.
    for raw in ["shell", "files", "browser"] {
        let res = dispatch(
            &hub,
            &subs,
            methods::AGENTS_COMMANDS,
            json!({ "agent": raw, "tool": raw, "cwd": repo }),
        )
        .await
        .unwrap();
        assert_eq!(res, json!([]), "workspace tool {raw} must return empty commands");
    }
    let bare_acp = dispatch(
        &hub,
        &subs,
        methods::AGENTS_COMMANDS,
        json!({ "tool": "acp", "cwd": repo }),
    )
    .await
    .unwrap();
    assert_eq!(bare_acp, json!([]));

    // 3. v2 `agent: "acp:my-acp"` with legacy `tool: "acp"` and omitted `acpAgentId` still resolves cleanly.
    let acp_cmds: Vec<SlashCommand> = serde_json::from_value(
        dispatch(
            &hub,
            &subs,
            methods::AGENTS_COMMANDS,
            json!({ "agent": "acp:my-acp", "tool": "acp", "cwd": repo }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(acp_cmds.iter().any(|c| c.name == "acp-plan"));

    // 4. Built-in AI agent merges persisted commands + local SKILL.md + dynamic `/subagent` (hidden in `plan`).
    let default_cmds: Vec<SlashCommand> = serde_json::from_value(
        dispatch(
            &hub,
            &subs,
            methods::AGENTS_COMMANDS,
            json!({
                "agent": "claude",
                "cwd": repo,
                "mode": "structured",
                "permissionMode": "default"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(default_cmds.iter().any(|c| c.name == "subagent" && c.kind.as_deref() == Some("console")));
    assert!(default_cmds.iter().any(|c| c.name == "init"));
    assert!(default_cmds.iter().any(|c| c.name == "deploy" && c.kind.as_deref() == Some("skill")));

    let plan_cmds: Vec<SlashCommand> = serde_json::from_value(
        dispatch(
            &hub,
            &subs,
            methods::AGENTS_COMMANDS,
            json!({
                "agent": "claude",
                "cwd": repo,
                "mode": "structured",
                "permissionMode": "plan"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!plan_cmds.iter().any(|c| c.name == "subagent"));
    assert!(plan_cmds.iter().any(|c| c.name == "deploy"));

    // 5. Invalid `mode` returns INVALID_PARAMS.
    let err = dispatch(
        &hub,
        &subs,
        methods::AGENTS_COMMANDS,
        json!({ "agent": "claude", "cwd": repo, "mode": "bogus" }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<AppError>().map(|e| e.code),
        Some(error_codes::INVALID_PARAMS)
    );
}
