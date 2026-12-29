use super::{advance_sub_seq, local_file_identity, open_local_preview_file, read_local_preview, LocalPreviewErr};

#[test]
fn local_preview_enforces_root_and_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let site = dir.path().join("site");
    let outside = dir.path().join("secret.txt");
    std::fs::create_dir_all(&site).unwrap();
    std::fs::write(&outside, "secret").unwrap();
    std::fs::write(site.join("ok.txt"), "hello").unwrap();

    assert_eq!(
        read_local_preview(&site.join("ok.txt").display().to_string(), Some(&site.display().to_string()), None, 50 * 1024 * 1024).unwrap(),
        b"hello"
    );
    assert!(read_local_preview(&outside.display().to_string(), Some(&site.display().to_string()), None, 50 * 1024 * 1024).is_err());
    assert!(read_local_preview(&site.display().to_string(), None, None, 50 * 1024 * 1024).is_err());
}

#[test]
fn local_preview_rejects_replaced_file_and_enforces_limit() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a.txt");
    let secret = dir.path().join("secret.txt");
    std::fs::write(&target, "original").unwrap();
    std::fs::write(&secret, "secret-data").unwrap();

    let f = open_local_preview_file(&target).unwrap();
    let meta = f.metadata().unwrap();
    let id_a = local_file_identity(&f, &meta).unwrap();
    drop(f);

    assert_eq!(
        read_local_preview(&target.display().to_string(), None, Some(id_a), 1024).unwrap(),
        b"original"
    );
    assert!(matches!(
        read_local_preview(&target.display().to_string(), None, Some(id_a), 4),
        Err(LocalPreviewErr::Other(_))
    ));

    std::fs::remove_file(&target).unwrap();
    std::fs::rename(&secret, &target).unwrap();

    assert!(matches!(
        read_local_preview(&target.display().to_string(), None, Some(id_a), 1024),
        Err(LocalPreviewErr::IdentityChanged)
    ));
}

#[test]
fn sub_seq_advances_only_contiguously_or_on_clear() {
    assert_eq!(advance_sub_seq(5, 6, Some("assistant_text"), None), 6);
    assert_eq!(advance_sub_seq(5, 8, Some("assistant_text"), None), 5);
    assert_eq!(advance_sub_seq(5, 0, Some("assistant_delta"), None), 5);
    assert_eq!(advance_sub_seq(5, 12, Some("cleared"), None), 12);
    assert_eq!(advance_sub_seq(12, 10, Some("cleared"), None), 12);
    // Rewind bridges truncated gaps when cur >= toSeq - 1, but never masks an earlier genuine gap
    assert_eq!(advance_sub_seq(5, 11, Some("rewound"), Some(6)), 11);
    assert_eq!(advance_sub_seq(4, 11, Some("rewound"), Some(6)), 4);
    assert_eq!(advance_sub_seq(12, 11, Some("rewound"), Some(6)), 12);
    assert_eq!(advance_sub_seq(0, 5, Some("rewound"), Some(1)), 5);
    assert_eq!(advance_sub_seq(5, 11, Some("rewound"), None), 5);
    assert_eq!(advance_sub_seq(5, 6, Some("rewound"), None), 6);
}

fn test_hub() -> (tempfile::TempDir, std::sync::Arc<super::ClientHub>, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    let dir = tempfile::tempdir().unwrap();
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let ev_sink = events.clone();
    let hub = super::ClientHub::new(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(move |v| ev_sink.lock().unwrap().push(v)),
    );
    (dir, hub, events)
}

async fn add_ssh_host(hub: &std::sync::Arc<super::ClientHub>, id: &str, port: u16) {
    hub.call(
        "hosts.save",
        serde_json::json!({
            "host": {
                "id": id,
                "name": "Test SSH",
                "kind": "ssh",
                "autoConnect": false,
                "ssh": {
                    "host": "127.0.0.1",
                    "port": port,
                    "user": "u",
                    "auth": "password",
                    "password": "p"
                }
            }
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn hosts_upgrade_ssh_failure_emits_error_and_clears_state() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", port).await;

    let err = hub
        .call("hosts.upgrade", serde_json::json!({ "id": "ssh-1" }))
        .await
        .unwrap_err();
    assert!(!err.to_string().is_empty());

    let up_evs: Vec<serde_json::Value> = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
        .cloned()
        .collect();
    assert!(up_evs.iter().any(|e| e["phase"] == "uploading"), "{up_evs:?}");
    let last = up_evs.last().unwrap();
    assert_eq!(last["phase"], "error", "{up_evs:?}");
    assert!(last["message"].as_str().unwrap_or("").starts_with("Upgrade failed: "), "{last:?}");
    assert_eq!(last["detail"]["key"], "upgrade.failed", "{last:?}");

    let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
    assert!(list["upgrades"].as_object().unwrap().is_empty(), "{list:?}");
}

#[tokio::test]
async fn hosts_cancel_upgrade_clears_state_and_emits_cancelled() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;

    let (tx, rx) = tokio::sync::watch::channel(false);
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        let seq = tracker.next_seq();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 1,
                seq,
                phase: "uploading".into(),
                message: "Detecting remote platform...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.detectingPlatform")),
                progress: Some(0.0),
                in_progress: true,
                restarting: false,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 0,
                cancel: Some(tx),
            },
        );
    }

    let list_before = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
    assert_eq!(list_before["upgrades"]["ssh-1"]["phase"], "uploading");
    assert_eq!(list_before["upgrades"]["ssh-1"]["detail"]["key"], "upgrade.detectingPlatform");
    assert_eq!(list_before["upgrades"]["ssh-1"]["seq"], 1);
    assert_eq!(list_before["upgradeSeq"], 1);

    hub.call("hosts.cancelUpgrade", serde_json::json!({ "id": "ssh-1" }))
        .await
        .unwrap();
    assert!(*rx.borrow());

    let list_after = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
    assert!(list_after["upgrades"].as_object().unwrap().is_empty());
    assert_eq!(list_after["upgradeSeq"], 2);

    let evs = events.lock().unwrap();
    let cancel_ev = evs
        .iter()
        .find(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "cancelled")
        .unwrap();
    assert_eq!(cancel_ev["seq"], 2);
}

#[tokio::test]
async fn restarting_ssh_connect_failure_immediately_emits_error() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;

    {
        let mut tracker = hub.upgrading.lock().unwrap();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 1,
                seq: 1,
                phase: "restarting".into(),
                message: "Restarting daemon...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                progress: None,
                in_progress: true,
                restarting: true,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 5,
                cancel: None,
            },
        );
    }

    hub.handle_reconnect_failure_during_upgrade("ssh-1", 6, 0, "SSH connection failed: connection refused", None, None, true, false);
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
    {
        let evs = events.lock().unwrap();
        let last = evs.last().unwrap();
        assert_eq!(last["type"], "upgrade");
        assert_eq!(last["phase"], "error");
        assert!(last["message"].as_str().unwrap_or("").starts_with("Reconnect failed after upgrade: "), "{last:?}");
        assert_eq!(last["detail"]["key"], "upgrade.reconnectFailed", "{last:?}");
    }

    // Transient post-SSH hello failure tolerates two retries before failing on the third
    events.lock().unwrap().clear();
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 2,
                seq: 2,
                phase: "restarting".into(),
                message: "Restarting daemon...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                progress: None,
                in_progress: true,
                restarting: true,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 6,
                cancel: None,
            },
        );
    }
    hub.handle_reconnect_failure_during_upgrade("ssh-1", 7, 0, "Connection closed", None, None, true, true);
    hub.handle_reconnect_failure_during_upgrade("ssh-1", 7, 0, "Connection closed", None, None, true, true);
    assert_eq!(hub.upgrading.lock().unwrap().active.get("ssh-1").unwrap().restart_fails, 2);
    assert!(events.lock().unwrap().is_empty());

    hub.handle_reconnect_failure_during_upgrade("ssh-1", 7, 0, "Connection closed", None, None, true, true);
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
    assert_eq!(events.lock().unwrap().last().unwrap()["phase"], "error");

    // Fatal code fails immediately even when ssh_was_opened is true
    events.lock().unwrap().clear();
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 3,
                seq: 3,
                phase: "restarting".into(),
                message: "Restarting daemon...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                progress: None,
                in_progress: true,
                restarting: true,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 7,
                cancel: None,
            },
        );
    }
    hub.handle_reconnect_failure_during_upgrade(
        "ssh-1",
        8,
        0,
        "AUTH_FAILED:Authentication failed (user u, method key)",
        None,
        Some("AUTH_FAILED"),
        true,
        true,
    );
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
    assert_eq!(events.lock().unwrap().last().unwrap()["phase"], "error");
}

#[tokio::test]
async fn stale_upgrade_generation_cannot_cancel_newer_upgrade() {
    let (_dir, hub, events) = test_hub();
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 2,
                seq: 1,
                phase: "restarting".into(),
                message: "Restarting daemon...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                progress: None,
                in_progress: true,
                restarting: true,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 0,
                cancel: None,
            },
        );
    }

    assert!(!hub.finish_upgrade_gen("ssh-1", 1, "error", "stale", None));
    assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));
    assert!(events.lock().unwrap().is_empty());

    assert!(hub.finish_upgrade_gen(
        "ssh-1",
        2,
        "done",
        "Upgrade complete",
        Some(yi_proto::ErrorDetail::new("upgrade.done")),
    ));
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
    assert_eq!(events.lock().unwrap().last().unwrap()["phase"], "done");
}

#[tokio::test]
async fn disconnect_cancels_active_upgrade() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;

    let (tx, rx) = tokio::sync::watch::channel(false);
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        let seq = tracker.next_seq();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 1,
                seq,
                phase: "uploading".into(),
                message: "Detecting remote platform...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.detectingPlatform")),
                progress: Some(0.0),
                in_progress: true,
                restarting: false,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 0,
                cancel: Some(tx),
            },
        );
    }

    hub.call("hosts.disconnect", serde_json::json!({ "id": "ssh-1" }))
        .await
        .unwrap();
    assert!(*rx.borrow());
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "cancelled"));
}

#[tokio::test]
async fn upgrade_events_and_snapshot_have_monotonic_seq() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", port).await;

    let _ = hub.call("hosts.upgrade", serde_json::json!({ "id": "ssh-1" })).await;
    let seqs: Vec<u64> = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
        .map(|e| e["seq"].as_u64().expect("upgrade event must carry seq"))
        .collect();
    assert!(seqs.len() >= 2, "{seqs:?}");
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seqs not strictly increasing: {seqs:?}");

    let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
    assert_eq!(list["upgradeSeq"].as_u64(), seqs.last().copied());
}

#[tokio::test]
async fn hosts_save_config_change_bumps_ver_and_cancels_upgrade_and_blocks_stale_config() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;
    hub.auto_tried.lock().unwrap().insert("ssh-1".into());

    let (tx, rx) = tokio::sync::watch::channel(false);
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        let seq = tracker.next_seq();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 1,
                seq,
                phase: "uploading".into(),
                message: "Uploading...".into(),
                detail: None,
                progress: Some(0.5),
                in_progress: true,
                restarting: false,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 0,
                cancel: Some(tx),
            },
        );
    }

    // Save with a changed port -> bumps config_ver, clears auto_tried, cancels upgrade
    add_ssh_host(&hub, "ssh-1", 2222).await;
    assert_eq!(hub.conn("ssh-1").config_ver.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!hub.auto_tried.lock().unwrap().contains("ssh-1"));
    assert!(*rx.borrow());
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "cancelled"));

    // Mismatched config_ver blocks stale reconnect failure / completion
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 2,
                seq: 2,
                phase: "restarting".into(),
                message: "Restarting daemon...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                progress: None,
                in_progress: true,
                restarting: true,
                restart_fails: 0,
                target_config_ver: 1,
                restart_after_conn_id: 0,
                cancel: None,
            },
        );
    }
    assert_eq!(
        hub.evaluate_reconnect_upgrade("ssh-1", 5, 0, true),
        super::ReconnectOutcome::KeepInProgress
    );
    hub.handle_reconnect_failure_during_upgrade("ssh-1", 5, 0, "SSH connection failed: old", None, None, true, false);
    assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));
}

#[tokio::test]
async fn pre_restart_conn_does_not_fail_or_consume_restarting_upgrade() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;

    {
        let mut tracker = hub.upgrading.lock().unwrap();
        let seq = tracker.next_seq();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 1,
                seq,
                phase: "restarting".into(),
                message: "Restarting daemon...".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                progress: None,
                in_progress: true,
                restarting: true,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 5,
                cancel: None,
            },
        );
    }

    // Pre-restart connection (conn_id <= 5) returning old version keeps restarting & requests shutdown
    assert_eq!(
        hub.evaluate_reconnect_upgrade("ssh-1", 5, 0, true),
        super::ReconnectOutcome::KeepAndShutdownOld
    );
    assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

    // Pre-restart connection failure (conn_id <= 5) does not abort restarting
    hub.handle_reconnect_failure_during_upgrade("ssh-1", 5, 0, "SSH connection failed: old", None, None, true, false);
    assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));
    assert!(events.lock().unwrap().is_empty());

    // Post-restart connection (conn_id > 5) with mismatch fails immediately
    assert!(matches!(
        hub.evaluate_reconnect_upgrade("ssh-1", 6, 0, true),
        super::ReconnectOutcome::Error(_, _, 2)
    ));
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
}

#[tokio::test]
async fn cancelled_waiting_upgrade_cannot_promote_to_uploading() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;

    let (tx, rx) = tokio::sync::watch::channel(false);
    {
        let mut tracker = hub.upgrading.lock().unwrap();
        let seq = tracker.next_seq();
        tracker.active.insert(
            "ssh-1".into(),
            super::ActiveUpgrade {
                gen: 1,
                seq,
                phase: "waiting".into(),
                message: "1 active session(s) running; will upgrade yi-agentd automatically once finished".into(),
                detail: Some(yi_proto::ErrorDetail::new("upgrade.waitingBusy").param("count", 1usize)),
                progress: None,
                in_progress: false,
                restarting: false,
                restart_fails: 0,
                target_config_ver: 0,
                restart_after_conn_id: 0,
                cancel: Some(tx),
            },
        );
    }

    hub.call("hosts.cancelUpgrade", serde_json::json!({ "id": "ssh-1" }))
        .await
        .unwrap();
    assert!(*rx.borrow());

    // Auto-upgrade attempt after cancel must return Ok(()) without promoting to uploading
    hub.upgrade_inner("ssh-1", Some(1), Some(0)).await.unwrap();
    assert!(hub.upgrading.lock().unwrap().active.is_empty());
    assert!(!events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "uploading"));
}

#[test]
fn adaptive_heartbeat_ramps_up_and_backs_off_per_network() {
    let mut hb = super::AdaptiveHeartbeat::default();
    // Holds at 45s during first 2 minutes in background
    assert_eq!(hb.current_secs("cellular", 30), 45);
    assert_eq!(hb.record_ok("cellular", 60), 45);
    // After 2 minutes, 2 consecutive oks step through 45 -> 90 -> 150 -> 210 -> 240
    assert_eq!(hb.record_ok("cellular", 130), 45);
    assert_eq!(hb.record_ok("cellular", 180), 90);
    assert_eq!(hb.record_ok("cellular", 270), 90);
    assert_eq!(hb.record_ok("cellular", 360), 150);
    // Failure steps back and clamps ceiling for cellular without affecting wifi
    assert_eq!(hb.record_fail("cellular"), 90);
    assert_eq!(hb.record_ok("cellular", 450), 90);
    assert_eq!(hb.record_ok("cellular", 540), 90);
    assert_eq!(hb.record_ok("wifi", 130), 45);
    assert_eq!(hb.record_ok("wifi", 180), 90);
}

#[tokio::test]
async fn mobile_notify_hook_filters_active_session_and_respects_show_preview() {
    let (_dir, hub, _events) = test_hub();
    add_ssh_host(&hub, "h1", 22).await;
    hub.enable_mobile_mode();

    let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<super::NativeNotification>::new()));
    let notes_c = notes.clone();
    hub.set_notify_hook(std::sync::Arc::new(move |n| notes_c.lock().unwrap().push(n)));

    let cancelled = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let cancelled_c = cancelled.clone();
    hub.set_cancel_notify_hook(std::sync::Arc::new(move |tag| cancelled_c.lock().unwrap().push(tag.to_string())));

    let conn = hub.conn("h1");
    let n_turn = yi_proto::Notification {
        method: "notify".into(),
        params: serde_json::json!({
            "sessionId": "s1",
            "title": "Claude reply finished",
            "body": "Secret code diff",
            "kind": "turn_end"
        }),
    };

    // Foreground + viewing h1::s1 + when=away -> suppressed
    hub.set_ui_state(Some(true), Some(Some(("h1".into(), "s1".into()))), Some("en".into()));
    assert_eq!(cancelled.lock().unwrap().as_slice(), &["h1::s1"]);
    hub.on_notify("h1", &conn, n_turn.clone());
    assert!(notes.lock().unwrap().is_empty());

    // Background + show_preview=true -> emits full title & body
    hub.set_ui_state(Some(false), Some(None), None);
    hub.on_notify("h1", &conn, n_turn.clone());
    {
        let g = notes.lock().unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].title, "Claude reply finished");
        assert_eq!(g[0].body, "Secret code diff");
        assert_eq!(g[0].tag, "h1::s1");
    }

    // Disable showPreview -> hides sensitive details
    notes.lock().unwrap().clear();
    hub.call("client.setSettings", serde_json::json!({ "settings": { "notify": { "showPreview": false } } }))
        .await
        .unwrap();
    let n_perm = yi_proto::Notification {
        method: "notify".into(),
        params: serde_json::json!({
            "sessionId": "s2",
            "title": "Bash awaiting approval",
            "body": "rm -rf secret",
            "kind": "permission"
        }),
    };
    hub.on_notify("h1", &conn, n_perm);
    {
        let g = notes.lock().unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].title, "Test SSH");
        assert_eq!(g[0].body, "A session is waiting for your approval");
        assert_eq!(g[0].body_detail.as_ref().map(|d| d.key.as_str()), Some("notify.hiddenPermission"));
        assert!(!g[0].body.contains("rm -rf"));
    }
}

#[test]
fn fatal_code_recognizes_structured_and_english_pairing_errors() {
    let coded: anyhow::Error = yi_proto::AppError::coded(
        yi_proto::error_codes::PAIRING_INVALID,
        "relay.deviceRevoked",
        "revoked",
    )
    .into();
    assert_eq!(super::fatal_code(&coded, &format!("{coded:#}")), Some("PAIRING_INVALID"));

    for msg in [
        "relay rejected: forbidden (4403)",
        "relay rejected: revoked (4410)",
        "this computer has removed your device; pair again",
        "please re-pair this device",
        "device identity verification failed: peer is not the computer originally paired",
        "this device has not completed pairing yet",
        "pairing has not been completed",
        "outdated relay version?",
        "outdated pairing link version",
        "incompatible older version",
    ] {
        let e = anyhow::anyhow!("{msg}");
        assert_eq!(super::fatal_code(&e, msg), Some("PAIRING_INVALID"), "msg={msg}");
    }

    let hk = anyhow::anyhow!("HOSTKEY_UNKNOWN:SHA256:abc");
    assert_eq!(super::fatal_code(&hk, &hk.to_string()), Some(crate::ssh::ERR_HOSTKEY_UNKNOWN));

    let transient = anyhow::anyhow!("connection timed out");
    assert_eq!(super::fatal_code(&transient, &transient.to_string()), None);
}

#[tokio::test]
async fn client_settings_returns_structured_detected_proxy_detail() {
    let manual = super::proxy_source_detail("127.0.0.1:7897".into(), yi_link::proxy::ProxySource::Manual);
    assert_eq!(manual.key, "proxy.detectedManual");
    assert_eq!(manual.params["addr"], "127.0.0.1:7897");

    let env = super::proxy_source_detail(
        "10.0.0.1:3128".into(),
        yi_link::proxy::ProxySource::Env("HTTPS_PROXY".into()),
    );
    assert_eq!(env.key, "proxy.detectedEnv");
    assert_eq!(env.params["addr"], "10.0.0.1:3128");
    assert_eq!(env.params["name"], "HTTPS_PROXY");

    let sys = super::proxy_source_detail("127.0.0.1:10809".into(), yi_link::proxy::ProxySource::System);
    assert_eq!(sys.key, "proxy.detectedSystem");
    assert_eq!(sys.params["addr"], "127.0.0.1:10809");

    let (_dir, hub, _events) = test_hub();
    let g = hub.call("client.getSettings", serde_json::json!({})).await.unwrap();
    assert!(g.as_object().unwrap().contains_key("detectedProxyDetail"));
}

fn attach_fake_rpc(
    hub: &std::sync::Arc<super::ClientHub>,
    id: &str,
    respond_to_ping: bool,
) -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (client_s, server_s) = tokio::io::duplex(8192);
    let (cr, cw) = tokio::io::split(client_s);
    let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
    let conn = hub.conn(id);
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id: 1,
        config_ver: 0,
        rpc,
    });
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_c = seen.clone();
    let handle = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(server_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let method = v["method"].as_str().unwrap_or("").to_string();
            seen_c.lock().unwrap().push(method.clone());
            if method == "ping" && !respond_to_ping {
                // Simulate blackholed half-open TCP socket
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                break;
            }
            let result = match method.as_str() {
                "ping" => serde_json::json!({ "ok": true }),
                "client.state" => serde_json::json!({ "background": v["params"]["background"] }),
                _ => serde_json::json!({}),
            };
            let resp = serde_json::json!({ "id": v["id"], "result": result });
            if sw.write_all(format!("{resp}\n").as_bytes()).await.is_err() {
                break;
            }
            let _ = sw.flush().await;
        }
    });
    (handle, seen)
}

#[tokio::test]
async fn foreground_resume_and_heartbeat_tick_probe_and_teardown_dead_connections() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "h-ok", 22).await;
    add_ssh_host(&hub, "h-dead", 22).await;
    hub.enable_mobile_mode();

    let (t1, seen1) = attach_fake_rpc(&hub, "h-ok", true);
    let (t2, _seen2) = attach_fake_rpc(&hub, "h-dead", false);

    // Background + heartbeat tick: h-ok survives, h-dead is torn down
    hub.set_lifecycle_state(false, None);
    let next_secs = hub.on_heartbeat_tick().await;
    assert_eq!(next_secs, 45);
    assert!(hub.connected("h-ok"));
    assert!(!hub.connected("h-dead"));
    assert!(seen1.lock().unwrap().iter().any(|m| m == "ping"));

    // Re-attach healthy h-ok and test short vs long foreground resume
    hub.on_foreground_resume(5);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(hub.connected("h-ok"));
    assert!(seen1.lock().unwrap().iter().any(|m| m == "client.state"));
    assert!(events.lock().unwrap().iter().any(|e| e["type"] == "lifecycle.resumed" && e["suspendedSecs"] == 5));

    // Long suspend (>= 20s) forces immediate teardown without waiting for ping timeout
    hub.set_lifecycle_state(false, None);
    hub.on_foreground_resume(25);
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert!(!hub.connected("h-ok"));

    // Network offline pauses reconnect & schedules 0s heartbeat; online unpauses
    hub.on_network_changed(false, "cellular".into());
    assert!(hub.is_reconnect_paused());
    assert_eq!(hub.on_heartbeat_tick().await, 0);
    hub.on_network_changed(true, "wifi".into());
    assert!(!hub.is_reconnect_paused());

    t1.abort();
    t2.abort();
}

fn attach_delayed_methods_rpc(
    hub: &std::sync::Arc<super::ClientHub>,
    id: &str,
    conn_id: u64,
    ping_delay: std::time::Duration,
    client_state_delay: std::time::Duration,
    legacy_no_client_state: bool,
) -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>, std::sync::Arc<crate::rpc::RpcConn>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (client_s, server_s) = tokio::io::duplex(8192);
    let (cr, cw) = tokio::io::split(client_s);
    let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
    let conn = hub.conn(id);
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id,
        config_ver: 0,
        rpc: rpc.clone(),
    });
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_c = seen.clone();
    let handle = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(server_s);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let writer = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if sw.write_all(msg.as_bytes()).await.is_err() {
                    break;
                }
                let _ = sw.flush().await;
            }
        });
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let method = v["method"].as_str().unwrap_or("").to_string();
            seen_c.lock().unwrap().push((method.clone(), v["params"].clone()));
            let delay = if method == "ping" {
                ping_delay
            } else if method == "client.state" {
                client_state_delay
            } else {
                std::time::Duration::ZERO
            };
            let tx_c = tx.clone();
            tokio::spawn(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let resp = if legacy_no_client_state && method == "client.state" {
                    serde_json::json!({
                        "id": v["id"],
                        "error": { "code": yi_proto::error_codes::METHOD_NOT_FOUND, "message": "not found" }
                    })
                } else {
                    let result = match method.as_str() {
                        "ping" => serde_json::json!({ "ok": true }),
                        "session.subscribe" => serde_json::json!({ "events": [], "hasMore": false }),
                        _ => serde_json::json!({}),
                    };
                    serde_json::json!({ "id": v["id"], "result": result })
                };
                let _ = tx_c.send(format!("{resp}\n"));
            });
        }
        writer.abort();
    });
    (handle, seen, rpc)
}

fn attach_delayed_ping_rpc(
    hub: &std::sync::Arc<super::ClientHub>,
    id: &str,
    ping_delay: std::time::Duration,
    legacy_no_client_state: bool,
) -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>, std::sync::Arc<crate::rpc::RpcConn>) {
    attach_delayed_methods_rpc(hub, id, 1, ping_delay, std::time::Duration::ZERO, legacy_no_client_state)
}

#[tokio::test]
async fn mobile_headless_start_and_suspend_disconnect_respects_network_changes() {
    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new_mobile(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
        true,
        false,
        false,
    );
    assert!(hub.stream_policy().interval.is_none());

    let scheduled = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let sched_c = scheduled.clone();
    hub.set_heartbeat_schedule_hook(std::sync::Arc::new(move |s| sched_c.lock().unwrap().push(s)));
    hub.sync_heartbeat_schedule();
    assert_eq!(scheduled.lock().unwrap().as_slice(), &[45]);

    let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<super::NativeNotification>::new()));
    let notes_c = notes.clone();
    hub.set_notify_hook(std::sync::Arc::new(move |n| notes_c.lock().unwrap().push(n)));
    add_ssh_host(&hub, "h1", 22).await;
    let conn = hub.conn("h1");
    hub.on_notify(
        "h1",
        &conn,
        yi_proto::Notification {
            method: "bots.event".into(),
            params: serde_json::json!({
                "type": "bots.notify", "title": "Bot", "body": "Ready", "botId": "b1"
            }),
        },
    );
    assert_eq!(notes.lock().unwrap().len(), 1);

    let (t, _seen, _rpc) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, false);
    assert!(hub.connected("h1"));
    hub.suspend_and_disconnect();
    assert!(!hub.connected("h1"));
    assert!(hub.is_reconnect_paused());
    assert_eq!(scheduled.lock().unwrap().last().copied(), Some(0));

    // Network changes while explicitly suspended must NOT resume reconnect or reschedule alarms
    hub.on_network_changed(false, "wifi".into());
    hub.on_network_changed(true, "wifi".into());
    assert!(hub.is_reconnect_paused());
    assert_eq!(scheduled.lock().unwrap().last().copied(), Some(0));

    hub.on_foreground_resume(0);
    assert!(!hub.is_reconnect_paused());
    t.abort();
}

#[tokio::test]
async fn foreground_resume_with_bg_service_keeps_conn_and_restores_legacy_paused_subs() {
    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new_mobile(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
        true,
        false,
        false,
    );
    add_ssh_host(&hub, "h1", 22).await;
    let (t1, seen1, rpc1) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, true);

    // Simulate legacy daemon entering background -> moves subs to paused_subs
    let conn = hub.conn("h1");
    conn.subs.lock().unwrap().insert("s-legacy".into(), 12);
    super::ClientHub::apply_client_state_rpc(&conn, &rpc1, true).await;
    assert!(conn.subs.lock().unwrap().is_empty());
    assert_eq!(conn.paused_subs.lock().unwrap().len(), 1);

    // Even after >= 20s in background, Android bg_service probes instead of blind teardown
    hub.on_foreground_resume(120);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(hub.connected("h1"));
    assert!(seen1.lock().unwrap().iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s-legacy"));

    // And if legacy sub was paused and connection later dropped before resume, resubscribe still restores it
    super::ClientHub::apply_client_state_rpc(&conn, &rpc1, true).await;
    assert_eq!(conn.paused_subs.lock().unwrap().len(), 1);
    assert!(super::ClientHub::teardown_if_same(&conn, &rpc1).await);
    t1.abort();

    let (t2, seen2, rpc2) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, true);
    hub.set_lifecycle(false, None);
    hub.on_foreground_resume(5);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(!rpc2.is_closed());
    assert!(seen2.lock().unwrap().iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s-legacy"));
    t2.abort();
}

#[tokio::test]
async fn teardown_if_same_spares_replaced_conn_and_heartbeat_rechecks_foreground() {
    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new_mobile(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
        true,
        false,
        false,
    );
    add_ssh_host(&hub, "h1", 22).await;

    let (t_old, _s_old, rpc_old) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, false);
    let (t_new, _s_new, rpc_new) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::from_millis(120), false);
    let conn = hub.conn("h1");
    assert!(!super::ClientHub::teardown_if_same(&conn, &rpc_old).await);
    assert!(hub.connected("h1"));
    assert!(!rpc_new.is_closed());

    // Move to foreground while heartbeat tick is mid-probe -> tick must return 0
    let hub_c = hub.clone();
    let tick = tokio::spawn(async move { hub_c.on_heartbeat_tick().await });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    hub.set_lifecycle(true, None);
    assert_eq!(tick.await.unwrap(), 0);

    t_old.abort();
    t_new.abort();
}

#[tokio::test]
async fn attempt_aborts_cleanly_when_suspended_during_hello() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new_mobile(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
        true,
        false,
        false,
    );
    add_ssh_host(&hub, "h1", 22).await;
    let h = hub.host("h1").unwrap();
    let conn = hub.conn("h1");

    // Case A: suspend_and_disconnect fires while `hello` handshake is still in flight
    let (client_s, server_s) = tokio::io::duplex(8192);
    let peer = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(server_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        if let Ok(Some(line)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            let resp = serde_json::json!({
                "id": v["id"],
                "result": { "daemonVersion": super::DAEMON_VERSION, "buildTime": yi_proto::build_time() }
            });
            let _ = sw.write_all(format!("{resp}\n").as_bytes()).await;
            let _ = sw.flush().await;
        }
    });

    let (cr, cw) = tokio::io::split(client_s);
    let attempt_task = tokio::spawn({
        let hub = hub.clone();
        let h = h.clone();
        let conn = conn.clone();
        async move {
            hub.finish_attempt("h1", &h, &conn, 1, 0, Box::new(cr), Box::new(cw))
                .await
        }
    });

    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    hub.suspend_and_disconnect();
    let res = attempt_task.await.unwrap();
    assert!(matches!(res, Ok(super::AttemptOutcome::Aborted)));
    assert!(!hub.connected("h1"));
    assert!(conn.rpc().is_none());
    let st = conn.status.lock().unwrap()["status"].as_str().map(str::to_string);
    assert!(!matches!(st.as_deref(), Some("connected" | "error")));
    peer.abort();

    // Case B: already suspended right before finish_attempt installs c.rpc
    let (client_s2, _server_s2) = tokio::io::duplex(8192);
    let (cr2, cw2) = tokio::io::split(client_s2);
    let res2 = hub
        .finish_attempt("h1", &h, &conn, 2, 0, Box::new(cr2), Box::new(cw2))
        .await;
    assert!(matches!(res2, Ok(super::AttemptOutcome::Aborted)));
    assert!(!hub.connected("h1"));
    assert!(conn.rpc().is_none());
}

#[tokio::test]
async fn network_probe_and_concurrent_lifecycle_use_latest_state() {
    async fn wait_until(mut pred: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !pred() {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for test condition");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new_mobile(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
        true,
        false,
        false,
    );
    add_ssh_host(&hub, "h1", 22).await;

    // Part A: move to foreground during in-flight network ping probe -> must sync background=false + resubscribe
    let (t1, seen1, rpc1) = attach_delayed_methods_rpc(
        &hub,
        "h1",
        1,
        std::time::Duration::from_millis(120),
        std::time::Duration::ZERO,
        false,
    );
    let conn = hub.conn("h1");
    conn.subs.lock().unwrap().insert("s1".into(), 5);
    hub.on_network_changed(true, "wifi".into());
    wait_until(|| seen1.lock().unwrap().iter().any(|(m, _)| m == "ping")).await;
    hub.on_foreground_resume(0);
    wait_until(|| {
        let log = seen1.lock().unwrap();
        log.iter().any(|(m, p)| m == "client.state" && p["background"] == false)
            && log.iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s1")
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    {
        let log = seen1.lock().unwrap();
        let last_bg = log
            .iter()
            .rev()
            .find(|(m, _)| m == "client.state")
            .and_then(|(_, p)| p["background"].as_bool());
        assert_eq!(last_bg, Some(false));
        assert!(log.iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s1"));
    }

    // Part B: suspend_and_disconnect during in-flight network ping probe -> tears down rather than re-applying state
    hub.set_lifecycle(false, None);
    wait_until(|| {
        seen1
            .lock()
            .unwrap()
            .last()
            .is_some_and(|(m, p)| m == "client.state" && p["background"] == true)
    })
    .await;
    let ping_before = seen1.lock().unwrap().iter().filter(|(m, _)| m == "ping").count();
    hub.on_network_changed(true, "wifi".into());
    wait_until(|| seen1.lock().unwrap().iter().filter(|(m, _)| m == "ping").count() > ping_before).await;
    hub.suspend_and_disconnect();
    wait_until(|| rpc1.is_closed()).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(!hub.connected("h1"));
    assert!(conn.rpc().is_none());
    assert!(rpc1.is_closed());
    t1.abort();

    // Part C: concurrent set_lifecycle(false) -> set_lifecycle(true) while client.state is slow -> ends in foreground
    hub.on_foreground_resume(0);
    let (t2, seen2, _rpc2) = attach_delayed_methods_rpc(
        &hub,
        "h1",
        2,
        std::time::Duration::ZERO,
        std::time::Duration::from_millis(60),
        false,
    );
    hub.set_lifecycle(false, None);
    wait_until(|| {
        seen2
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "client.state" && p["background"] == true)
    })
    .await;
    hub.set_lifecycle(true, None);
    wait_until(|| {
        seen2
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "client.state" && p["background"] == false)
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let last_bg2 = seen2
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(m, _)| m == "client.state")
        .and_then(|(_, p)| p["background"].as_bool());
    assert_eq!(last_bg2, Some(false));
    t2.abort();
}

#[tokio::test]
async fn teardown_if_same_waits_for_bulk_before_closing_rpc_and_spares_new_bulk() {
    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new_mobile(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
        true,
        false,
        false,
    );
    add_ssh_host(&hub, "h1", 22).await;
    let conn = hub.conn("h1");

    let make_bulk_rpc = || {
        let (c_s, s_s) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(c_s);
        let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
        (rpc, s_s)
    };

    // Part A: rpc.close() must wait for bulk cleanup instead of waking ensure_loop early
    let (t1, _seen1, rpc1) = attach_delayed_methods_rpc(
        &hub,
        "h1",
        1,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        false,
    );
    let (bulk1, _bulk1_peer) = make_bulk_rpc();
    *conn.bulk.lock().await = super::Bulk {
        conn_id: 1,
        cmd: None,
        local: true,
        rpc: Some(bulk1.clone()),
        ..super::Bulk::default()
    };
    let bulk_guard = conn.bulk.lock().await;
    let td1 = tokio::spawn({
        let conn = conn.clone();
        let rpc1 = rpc1.clone();
        async move { super::ClientHub::teardown_if_same(&conn, &rpc1).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    assert!(conn.rpc().is_none());
    assert!(!rpc1.is_closed());
    drop(bulk_guard);
    assert!(td1.await.unwrap());
    assert!(rpc1.is_closed());
    assert!(bulk1.is_closed());
    t1.abort();

    // Part B: replacement rpc/bulk installed while waiting on bulk lock must NOT be clobbered
    let (t2, _seen2, rpc2) = attach_delayed_methods_rpc(
        &hub,
        "h1",
        2,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        false,
    );
    let (bulk2, _bulk2_peer) = make_bulk_rpc();
    *conn.bulk.lock().await = super::Bulk {
        conn_id: 2,
        cmd: None,
        local: true,
        rpc: Some(bulk2.clone()),
        ..super::Bulk::default()
    };
    let mut bulk_guard2 = conn.bulk.lock().await;
    let td2 = tokio::spawn({
        let conn = conn.clone();
        let rpc2 = rpc2.clone();
        async move { super::ClientHub::teardown_if_same(&conn, &rpc2).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    assert!(conn.rpc().is_none());

    let (t3, _seen3, rpc3) = attach_delayed_methods_rpc(
        &hub,
        "h1",
        3,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        false,
    );
    let (bulk3, _bulk3_peer) = make_bulk_rpc();
    *bulk_guard2 = super::Bulk {
        conn_id: 3,
        cmd: None,
        local: true,
        rpc: Some(bulk3.clone()),
        ..super::Bulk::default()
    };
    drop(bulk_guard2);

    assert!(td2.await.unwrap());
    assert!(rpc2.is_closed());
    assert!(!rpc3.is_closed());
    assert!(!bulk3.is_closed());
    assert_eq!(conn.bulk.lock().await.conn_id, 3);
    t2.abort();
    t3.abort();
}

#[tokio::test]
async fn hosts_upgrade_uses_dedicated_ssh_session_instead_of_reusing_stalled_main_conn() {
    const TEST_SERVER_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCwAAAJCq6uhQquro\n\
UAAAAAtzc2gtZWQyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCw\n\
AAAEBFtlVUVD14fFm+2t0rko+Q3HN0Ew6aLuXwKoIyg0ACcJ0QD4TjXCCIS0ky6h74sFJs\n\
PZJFJNZSyPwAeBgCJlULAAAACbLiytRAtefE1AECAwQ=\n\
-----END OPENSSH PRIVATE KEY-----\n";

    struct UpgradeMockHandler {
        conn_idx: usize,
    }

    impl russh::server::Handler for UpgradeMockHandler {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if self.conn_idx == 1 {
                // Simulate a stalled main SSH session: accept exec and never send data/EOF/close.
                session.channel_success(channel)?;
            } else {
                session.channel_success(channel)?;
                session.data(channel, b"Linux testarch\nYI_AGENTD_OK\n".as_slice())?;
                session.exit_status_request(channel, 0)?;
                session.eof(channel)?;
                session.close(channel)?;
            }
            Ok(())
        }
    }

    let host_key = russh::keys::decode_secret_key(TEST_SERVER_KEY, None).unwrap();
    let fp = host_key
        .public_key()
        .fingerprint(russh::keys::HashAlg::Sha256)
        .to_string();
    let mut cfg = russh::server::Config::default();
    cfg.keys.push(host_key);
    cfg.auth_rejection_time = std::time::Duration::ZERO;
    cfg.auth_rejection_time_initial = Some(std::time::Duration::ZERO);
    let cfg = std::sync::Arc::new(cfg);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accepted_srv = accepted.clone();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let conn_idx = accepted_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let cfg = cfg.clone();
            tokio::spawn(async move {
                if let Ok(running) =
                    russh::server::run_stream(cfg, stream, UpgradeMockHandler { conn_idx }).await
                {
                    let _ = running.await;
                }
            });
        }
    });

    let (_dir, hub, _events) = test_hub();
    add_ssh_host(&hub, "ssh-1", port).await;
    hub.known
        .approved
        .lock()
        .unwrap()
        .insert(format!("127.0.0.1:{port}"), fp);

    let target = crate::hosts::SshTarget {
        host: "127.0.0.1".into(),
        port,
        user: "u".into(),
        auth: "password".into(),
        key_path: String::new(),
        key_text: String::new(),
        passphrase: String::new(),
        password: "p".into(),
        jump_host_id: String::new(),
    };
    let conn1 = std::sync::Arc::new(
        crate::ssh::connect(&target, None, hub.known.clone())
            .await
            .unwrap(),
    );
    let host_conn = hub.conn("ssh-1");
    let ver = host_conn
        .config_ver
        .load(std::sync::atomic::Ordering::SeqCst);
    *host_conn.ssh.lock().unwrap() = Some(super::BoundSsh {
        config_ver: ver,
        session: conn1.clone(),
    });

    let err = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        hub.call("hosts.upgrade", serde_json::json!({ "id": "ssh-1" })),
    )
    .await
    .expect("hosts.upgrade hung on stalled main SSH connection")
    .unwrap_err();

    assert!(err.to_string().contains("yi-agentd-linux-testarch"), "{err:#}");
    assert!(accepted.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    assert!(!conn1.is_closed());

    conn1.close().await;
    server_task.abort();
}

#[tokio::test]
async fn request_daemon_restart_falls_back_to_ssh_stop_when_main_rpc_is_missing_or_stalled() {
    const TEST_SERVER_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCwAAAJCq6uhQquro\n\
UAAAAAtzc2gtZWQyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCw\n\
AAAEBFtlVUVD14fFm+2t0rko+Q3HN0Ew6aLuXwKoIyg0ACcJ0QD4TjXCCIS0ky6h74sFJs\n\
PZJFJNZSyPwAeBgCJlULAAAACbLiytRAtefE1AECAwQ=\n\
-----END OPENSSH PRIVATE KEY-----\n";

    struct CmdRecordHandler {
        cmds: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl russh::server::Handler for CmdRecordHandler {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.cmds
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(data).to_string());
            session.channel_success(channel)?;
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
            Ok(())
        }
    }

    let host_key = russh::keys::decode_secret_key(TEST_SERVER_KEY, None).unwrap();
    let fp = host_key
        .public_key()
        .fingerprint(russh::keys::HashAlg::Sha256)
        .to_string();
    let mut cfg = russh::server::Config::default();
    cfg.keys.push(host_key);
    cfg.auth_rejection_time = std::time::Duration::ZERO;
    cfg.auth_rejection_time_initial = Some(std::time::Duration::ZERO);
    let cfg = std::sync::Arc::new(cfg);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cmds = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let cmds_srv = cmds.clone();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cmds = cmds_srv.clone();
            let cfg = cfg.clone();
            tokio::spawn(async move {
                if let Ok(running) =
                    russh::server::run_stream(cfg, stream, CmdRecordHandler { cmds }).await
                {
                    let _ = running.await;
                }
            });
        }
    });

    let (_dir, hub, _events) = test_hub();
    add_ssh_host(&hub, "ssh-1", port).await;
    hub.known
        .approved
        .lock()
        .unwrap()
        .insert(format!("127.0.0.1:{port}"), fp);

    let target = crate::hosts::SshTarget {
        host: "127.0.0.1".into(),
        port,
        user: "u".into(),
        auth: "password".into(),
        key_path: String::new(),
        key_text: String::new(),
        passphrase: String::new(),
        password: "p".into(),
        jump_host_id: String::new(),
    };
    let ssh_sess = std::sync::Arc::new(
        crate::ssh::connect(&target, None, hub.known.clone())
            .await
            .unwrap(),
    );
    let platform = crate::deploy::Platform {
        os: "linux".into(),
        arch: "x86_64".into(),
        yi_agentd_present: true,
        remote_gzip: true,
    };
    let ssh_restart = (ssh_sess.clone(), platform.clone());

    let conn = hub.conn("ssh-1");
    conn.running
        .store(true, std::sync::atomic::Ordering::SeqCst);

    // Case A: bound_rpc is None -> falls back to `yi-agentd stop` over dedicated SSH
    hub.request_daemon_restart("ssh-1", &conn, 0, Some(&ssh_restart))
        .await;
    assert_eq!(cmds.lock().unwrap().as_slice(), &[platform.command("stop")]);
    cmds.lock().unwrap().clear();

    // Case B: bound_rpc stalls on daemon.shutdown -> 3s timeout, closes stalled rpc, falls back to SSH `stop`
    let (client_s, _stalled_server_s) = tokio::io::duplex(8192);
    let (cr, cw) = tokio::io::split(client_s);
    let stalled_rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id: 1,
        config_ver: 0,
        rpc: stalled_rpc.clone(),
    });
    hub.request_daemon_restart("ssh-1", &conn, 0, Some(&ssh_restart))
        .await;
    assert!(stalled_rpc.is_closed());
    assert_eq!(cmds.lock().unwrap().as_slice(), &[platform.command("stop")]);
    cmds.lock().unwrap().clear();
    *conn.rpc.lock().unwrap() = None;

    // Case C: bound_rpc responds to daemon.shutdown -> no SSH `stop` fallback needed
    let (t_ok, seen_ok, ok_rpc) = attach_delayed_methods_rpc(
        &hub,
        "ssh-1",
        2,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        false,
    );
    hub.request_daemon_restart("ssh-1", &conn, 0, Some(&ssh_restart))
        .await;
    assert!(seen_ok
        .lock()
        .unwrap()
        .iter()
        .any(|(m, _)| m == "daemon.shutdown"));
    assert!(cmds.lock().unwrap().is_empty());

    ok_rpc.close();
    t_ok.abort();
    ssh_sess.close().await;
    server_task.abort();
}

fn spawn_mock_daemon_rpc(
    daemon_version: &'static str,
    build_time: u64,
    busy_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> (
    tokio::task::JoinHandle<()>,
    super::BoxR,
    super::BoxW,
) {
    spawn_mock_daemon_rpc_with_delay(
        daemon_version,
        build_time,
        busy_sessions,
        std::time::Duration::ZERO,
        None,
    )
}

fn spawn_mock_daemon_rpc_with_delay(
    daemon_version: &'static str,
    build_time: u64,
    busy_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    client_state_delay: std::time::Duration,
    on_client_state: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> (
    tokio::task::JoinHandle<()>,
    super::BoxR,
    super::BoxW,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (client_s, server_s) = tokio::io::duplex(16384);
    let peer = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(server_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let method = v["method"].as_str().unwrap_or("");
            if method == yi_proto::methods::CLIENT_STATE {
                if let Some(ref flag) = on_client_state {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if !client_state_delay.is_zero() {
                    tokio::time::sleep(client_state_delay).await;
                }
            }
            let result = match method {
                "hello" => serde_json::json!({
                    "daemonVersion": daemon_version,
                    "buildTime": build_time,
                }),
                "session.list" => {
                    let n = busy_sessions.load(std::sync::atomic::Ordering::SeqCst);
                    let list: Vec<serde_json::Value> = (0..n)
                        .map(|i| {
                            serde_json::json!({
                                "id": format!("s-{i}"),
                                "status": if i % 2 == 0 { "running" } else { "waiting-permission" },
                            })
                        })
                        .collect();
                    serde_json::Value::Array(list)
                }
                _ => serde_json::json!({}),
            };
            let resp = serde_json::json!({
                "id": v["id"],
                "result": result,
            });
            if sw.write_all(format!("{resp}\n").as_bytes()).await.is_err() {
                break;
            }
            if sw.flush().await.is_err() {
                break;
            }
        }
    });
    let (cr, cw) = tokio::io::split(client_s);
    (peer, Box::new(cr), Box::new(cw))
}

async fn wait_for_condition(mut pred: impl FnMut() -> bool, desc: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !pred() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for condition: {desc}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_upgrade_arms_waiting_reliably_on_initial_connect_without_status_race() {
    for iter in 0..10 {
        let (_dir, hub, _events) = test_hub();
        let id = format!("ssh-race-{iter}");
        add_ssh_host(&hub, &id, 22).await;
        let h = hub.host(&id).unwrap();
        let conn = hub.conn(&id);
        // Match ensure_loop's pre-attempt state where status is still "connecting"
        hub.set_status(&id, serde_json::json!({"status": "connecting"}));

        let busy = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let (peer, cr, cw) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy);
        let outcome = hub
            .finish_attempt(&id, &h, &conn, 1, 0, cr, cw)
            .await
            .unwrap();
        let rpc = match outcome {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };

        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get(&id)
                    .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
            },
            "waiting upgrade visible after initial connect",
        )
        .await;

        let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
        assert_eq!(list["upgrades"][&id]["phase"], "waiting", "{list:?}");
        assert_eq!(list["upgrades"][&id]["detail"]["key"], "upgrade.waitingBusy");
        assert_eq!(list["upgrades"][&id]["detail"]["params"]["count"], 2);
        // Waiting alone must not permanently mark auto_tried
        assert!(!hub.auto_tried.lock().unwrap().contains(&id));

        rpc.close();
        peer.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_upgrade_rearms_after_transient_disconnect_and_fast_reconnect() {
    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;
    let h = hub.host("ssh-1").unwrap();
    let conn = hub.conn("ssh-1");

    // 1) Initial connect with 1 busy session -> enters waiting
    hub.set_status("ssh-1", serde_json::json!({"status": "connecting"}));
    let busy1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy1);
    let rpc1 = match hub
        .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    wait_for_condition(
        || {
            hub.upgrading
                .lock()
                .unwrap()
                .active
                .get("ssh-1")
                .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
        },
        "initial waiting state",
    )
    .await;

    // 2) Transient disconnect: old watcher wakes on rpc.wait_closed(), clears waiting, does NOT burn auto_tried
    rpc1.close();
    super::ClientHub::teardown_conn(&conn).await;
    hub.set_status("ssh-1", serde_json::json!({"status": "disconnected"}));
    peer1.abort();
    wait_for_condition(
        || !hub.upgrading.lock().unwrap().active.contains_key("ssh-1"),
        "waiting cleared after disconnect",
    )
    .await;
    assert!(!hub.auto_tried.lock().unwrap().contains("ssh-1"));

    // 3) Reconnect with conn_id = 2 and 2 busy sessions -> re-arms waiting cleanly!
    hub.set_status("ssh-1", serde_json::json!({"status": "connecting"}));
    let busy2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
    let (peer2, cr2, cw2) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy2);
    let rpc2 = match hub
        .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    wait_for_condition(
        || {
            hub.upgrading
                .lock()
                .unwrap()
                .active
                .get("ssh-1")
                .is_some_and(|u| {
                    u.phase == "waiting"
                        && u.detail
                            .as_ref()
                            .and_then(|d| d.params.get("count"))
                            .and_then(|v| v.as_u64())
                            == Some(2)
                })
        },
        "re-armed waiting after disconnect",
    )
    .await;

    // 4) Fast reconnect (conn_id = 3) BEFORE conn_id = 2's watcher exits:
    //    must supersede waiting seamlessly with no spurious `cancelled` event
    let ev_idx_before_fast = events.lock().unwrap().len();
    let busy3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(3));
    let (peer3, cr3, cw3) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy3);
    let rpc3 = match hub
        .finish_attempt("ssh-1", &h, &conn, 3, 0, cr3, cw3)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    wait_for_condition(
        || {
            hub.upgrading
                .lock()
                .unwrap()
                .active
                .get("ssh-1")
                .is_some_and(|u| {
                    u.phase == "waiting"
                        && u.detail
                            .as_ref()
                            .and_then(|d| d.params.get("count"))
                            .and_then(|v| v.as_u64())
                            == Some(3)
                })
        },
        "fast reconnect superseded waiting with count=3",
    )
    .await;

    // Give the old conn_id=2 task time to unwind and verify it did not emit cancelled or clear active waiting
    rpc2.close();
    peer2.abort();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
    assert_eq!(list["upgrades"]["ssh-1"]["phase"], "waiting", "{list:?}");
    assert_eq!(list["upgrades"]["ssh-1"]["detail"]["params"]["count"], 3);

    let fast_evs: Vec<serde_json::Value> = events
        .lock()
        .unwrap()
        .iter()
        .skip(ev_idx_before_fast)
        .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
        .cloned()
        .collect();
    assert!(
        !fast_evs.iter().any(|e| e["phase"] == "cancelled"),
        "fast reconnect must not emit spurious cancelled: {fast_evs:?}"
    );

    rpc3.close();
    peer3.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_upgrade_respects_explicit_cancel_across_reconnect_and_resets_on_config_save() {
    let (_dir, hub, _events) = test_hub();
    add_ssh_host(&hub, "ssh-1", 22).await;
    let h = hub.host("ssh-1").unwrap();
    let conn = hub.conn("ssh-1");

    // 1) Initial connect -> enters waiting
    let busy1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy1);
    let rpc1 = match hub
        .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    wait_for_condition(
        || {
            hub.upgrading
                .lock()
                .unwrap()
                .active
                .get("ssh-1")
                .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
        },
        "initial waiting before explicit cancel",
    )
    .await;

    // 2) User explicitly cancels -> marks auto_tried and clears waiting
    hub.call("hosts.cancelUpgrade", serde_json::json!({ "id": "ssh-1" }))
        .await
        .unwrap();
    assert!(hub.auto_tried.lock().unwrap().contains("ssh-1"));
    assert!(!hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

    rpc1.close();
    super::ClientHub::teardown_conn(&conn).await;
    peer1.abort();

    // 3) Subsequent reconnect must respect explicit cancel and NOT re-arm
    let busy2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let (peer2, cr2, cw2) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy2);
    let rpc2 = match hub
        .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(!hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

    rpc2.close();
    super::ClientHub::teardown_conn(&conn).await;
    peer2.abort();

    // 4) Updating host config via hosts.save clears auto_tried -> reconnect arms waiting again
    add_ssh_host(&hub, "ssh-1", 2222).await;
    assert!(!hub.auto_tried.lock().unwrap().contains("ssh-1"));
    let h2 = hub.host("ssh-1").unwrap();
    let ver = conn.config_ver.load(std::sync::atomic::Ordering::SeqCst);
    let busy3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let (peer3, cr3, cw3) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy3);
    let rpc3 = match hub
        .finish_attempt("ssh-1", &h2, &conn, 3, ver, cr3, cw3)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    wait_for_condition(
        || {
            hub.upgrading
                .lock()
                .unwrap()
                .active
                .get("ssh-1")
                .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
        },
        "waiting armed again after hosts.save config change",
    )
    .await;

    rpc3.close();
    peer3.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_upgrade_promotes_when_idle_and_does_not_loop_after_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "ssh-1", closed_port).await;
    let h = hub.host("ssh-1").unwrap();
    let conn = hub.conn("ssh-1");

    // 1) Connect with 0 busy sessions -> auto_upgrade promotes to upgrade_inner, burns auto_tried, and fails cleanly
    let busy0 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy0.clone());
    let rpc1 = match hub
        .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    wait_for_condition(
        || {
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "error")
        },
        "upgrade_inner emitted error on unreachable SSH port",
    )
    .await;
    assert!(hub.auto_tried.lock().unwrap().contains("ssh-1"));

    rpc1.close();
    super::ClientHub::teardown_conn(&conn).await;
    peer1.abort();

    // 2) Reconnect with 0 busy sessions -> must NOT retry automatically
    let ev_count = events.lock().unwrap().len();
    let (peer2, cr2, cw2) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy0);
    let rpc2 = match hub
        .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let new_up_evs: Vec<serde_json::Value> = events
        .lock()
        .unwrap()
        .iter()
        .skip(ev_count)
        .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
        .cloned()
        .collect();
    assert!(
        new_up_evs.is_empty(),
        "failed auto-upgrade must not retry on reconnect: {new_up_evs:?}"
    );

    rpc2.close();
    peer2.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_upgrade_fast_reconnect_handoff_avoids_cancelled_flash_and_clears_on_abort() {
    let (_dir, hub, events) = test_hub();
    hub.enable_mobile_mode();
    add_ssh_host(&hub, "ssh-1", 22).await;
    let h = hub.host("ssh-1").unwrap();
    let conn = hub.conn("ssh-1");

    // 1) Initial connect in foreground -> enters waiting with count = 1
    let busy1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy1);
    let rpc1 = match hub
        .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    wait_for_condition(
        || {
            hub.upgrading
                .lock()
                .unwrap()
                .active
                .get("ssh-1")
                .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
        },
        "initial waiting state before delayed handoff",
    )
    .await;

    // 2) Case A: Move to background so conn_id = 2 pauses for 80ms inside sync_rpc_lifecycle
    //    AFTER replacing c.rpc and closing rpc1, BEFORE reaching arm_waiting_upgrade.
    //    Old watcher wakes immediately on rpc1.wait_closed() and must hand off without emitting cancelled.
    hub.set_lifecycle(false, None);
    let ev_idx_before_handoff = events.lock().unwrap().len();
    let busy2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(3));
    let (peer2, cr2, cw2) = spawn_mock_daemon_rpc_with_delay(
        "0.0.1+old",
        1,
        busy2,
        std::time::Duration::from_millis(80),
        None,
    );
    let rpc2 = match hub
        .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
        .await
        .unwrap()
    {
        super::AttemptOutcome::Connected(rpc, _) => rpc,
        super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
    };
    assert!(rpc1.is_closed());
    wait_for_condition(
        || {
            hub.upgrading
                .lock()
                .unwrap()
                .active
                .get("ssh-1")
                .is_some_and(|u| {
                    u.phase == "waiting"
                        && u.detail
                            .as_ref()
                            .and_then(|d| d.params.get("count"))
                            .and_then(|v| v.as_u64())
                            == Some(3)
                })
        },
        "delayed fast reconnect updated waiting to count=3",
    )
    .await;
    let handoff_evs: Vec<serde_json::Value> = events
        .lock()
        .unwrap()
        .iter()
        .skip(ev_idx_before_handoff)
        .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
        .cloned()
        .collect();
    assert!(
        !handoff_evs.iter().any(|e| e["phase"] == "cancelled"),
        "delayed fast reconnect must not emit spurious cancelled: {handoff_evs:?}"
    );
    peer1.abort();

    // 3) Case B: Start conn_id = 3 holding CLIENT_STATE for 5s inside sync_rpc_lifecycle (closing rpc2
    //    so old watcher exits via handoff), wait until peer3 actually receives CLIENT_STATE, then suspend
    //    mid-handshake -> suspend_and_disconnect closes rpc3 immediately and abort fallback clears waiting!
    let ev_idx_before_abort = events.lock().unwrap().len();
    let busy3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
    let state_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (peer3, cr3, cw3) = spawn_mock_daemon_rpc_with_delay(
        "0.0.1+old",
        1,
        busy3,
        std::time::Duration::from_secs(5),
        Some(state_seen.clone()),
    );
    let attempt_task = tokio::spawn({
        let hub = hub.clone();
        let h = h.clone();
        let conn = conn.clone();
        async move { hub.finish_attempt("ssh-1", &h, &conn, 3, 0, cr3, cw3).await }
    });
    // Wait until conn_id = 3 has installed c.rpc, closed rpc2, and entered CLIENT_STATE
    wait_for_condition(
        || rpc2.is_closed() && state_seen.load(std::sync::atomic::Ordering::SeqCst),
        "conn_id=3 replaced c.rpc, closed rpc2, and entered CLIENT_STATE",
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    // Waiting must still be present during handoff before abort
    assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

    // Abort mid-handshake before conn_id = 3 reaches arm_waiting_upgrade
    hub.suspend_and_disconnect();
    let res = attempt_task.await.unwrap();
    assert!(matches!(res, Ok(super::AttemptOutcome::Aborted)));
    assert!(
        !hub.upgrading.lock().unwrap().active.contains_key("ssh-1"),
        "abort after handoff must not leave stale waiting entry"
    );
    let abort_evs: Vec<serde_json::Value> = events
        .lock()
        .unwrap()
        .iter()
        .skip(ev_idx_before_abort)
        .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
        .cloned()
        .collect();
    assert!(
        abort_evs.iter().any(|e| e["phase"] == "cancelled"),
        "abort after handoff must emit cancelled: {abort_evs:?}"
    );

    peer2.abort();
    peer3.abort();
}

#[tokio::test]
async fn local_host_name_is_normalized_on_load_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let legacy_hosts = serde_json::json!([
        {
            "id": "local",
            "name": "\u{672c}\u{673a}",
            "kind": "local",
            "autoConnect": false,
            "installService": false
        },
        {
            "id": "ssh-1",
            "name": "Dev Box",
            "kind": "ssh",
            "autoConnect": false,
            "installService": false
        }
    ]);
    std::fs::write(
        dir.path().join("hosts.json"),
        serde_json::to_string_pretty(&legacy_hosts).unwrap(),
    )
    .unwrap();

    let hub = super::ClientHub::new(
        dir.path().to_path_buf(),
        None,
        true,
        std::sync::Arc::new(|_| {}),
    );

    let names = hub.host_names();
    assert_eq!(names.get("local").map(String::as_str), Some("Local"));
    assert_eq!(names.get("ssh-1").map(String::as_str), Some("Dev Box"));

    let saved_store = super::HostStore::load(dir.path());
    assert_eq!(saved_store.get("local").unwrap().name, "Local");
    assert_eq!(saved_store.get("ssh-1").unwrap().name, "Dev Box");

    let saved = hub
        .call(
            "hosts.save",
            serde_json::json!({
                "host": {
                    "id": "local",
                    "name": "\u{672c}\u{673a}",
                    "kind": "local",
                    "autoConnect": false,
                    "installService": false
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved["name"].as_str(), Some("Local"));
    assert_eq!(hub.host_names().get("local").map(String::as_str), Some("Local"));
}

#[tokio::test]
async fn per_session_sub_lock_serializes_unsubscribe_and_subscribe_without_blocking_other_sessions() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (_dir, hub, _events) = test_hub();
    add_ssh_host(&hub, "h1", 22).await;

    let (client_s, server_s) = tokio::io::duplex(16384);
    let (cr, cw) = tokio::io::split(client_s);
    let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
    let conn = hub.conn("h1");
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id: 1,
        config_ver: 0,
        rpc: rpc.clone(),
    });
    conn.subs.lock().unwrap().insert("s1".into(), 10);

    let wire_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let wire_log2 = wire_log.clone();
    let unsub_entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let unsub_entered2 = unsub_entered.clone();
    let release_unsub = std::sync::Arc::new(tokio::sync::Notify::new());
    let release_unsub2 = release_unsub.clone();

    let peer = tokio::spawn(async move {
        let (sr, sw) = tokio::io::split(server_s);
        let sw = std::sync::Arc::new(tokio::sync::Mutex::new(sw));
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = v["id"].clone();
            let method = v["method"].as_str().unwrap_or("").to_string();
            let sid = v["params"]["sessionId"].as_str().unwrap_or("").to_string();
            wire_log2.lock().unwrap().push((method.clone(), sid.clone()));
            let sw = sw.clone();
            let ue = unsub_entered2.clone();
            let ru = release_unsub2.clone();
            tokio::spawn(async move {
                if method == "session.unsubscribe" && sid == "s1" {
                    ue.notify_one();
                    ru.notified().await;
                }
                let result = if method == "session.subscribe" {
                    serde_json::json!({ "events": [], "hasMore": false })
                } else {
                    serde_json::Value::Null
                };
                let resp = serde_json::json!({ "id": id, "result": result });
                let mut w = sw.lock().await;
                let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                let _ = w.flush().await;
            });
        }
    });

    let hub_u = hub.clone();
    let t_unsub = tokio::spawn(async move {
        hub_u
            .rpc("h1", "session.unsubscribe", serde_json::json!({ "sessionId": "s1" }))
            .await
    });
    // Wait until `session.unsubscribe(s1)` is actually in flight on the wire.
    tokio::time::timeout(std::time::Duration::from_secs(2), unsub_entered.notified())
        .await
        .unwrap();

    // Start `session.subscribe(s1, sinceSeq=10)` concurrently — it must wait behind s1's unsubscribe.
    let hub_s1 = hub.clone();
    let t_sub1 = tokio::spawn(async move {
        hub_s1
            .rpc("h1", "session.subscribe", serde_json::json!({ "sessionId": "s1", "sinceSeq": 10 }))
            .await
    });

    // Meanwhile `session.subscribe(s2)` on a DIFFERENT session must complete immediately without being blocked by s1.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        hub.rpc("h1", "session.subscribe", serde_json::json!({ "sessionId": "s2", "sinceSeq": 5 })),
    )
    .await
    .unwrap()
    .unwrap();

    // While s1's unsubscribe is still held, s1's subscribe must NOT have been sent on the wire yet.
    assert!(
        !wire_log.lock().unwrap().iter().any(|(m, s)| m == "session.subscribe" && s == "s1"),
        "s1 subscribe overtook in-flight s1 unsubscribe: {:?}",
        *wire_log.lock().unwrap()
    );

    // Release s1's unsubscribe -> s1's subscribe then executes and preserves `sinceSeq = 10` even on empty events.
    release_unsub.notify_one();
    t_unsub.await.unwrap().unwrap();
    t_sub1.await.unwrap().unwrap();

    let s1_ops: Vec<String> = wire_log
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, s)| s == "s1")
        .map(|(m, _)| m.clone())
        .collect();
    assert_eq!(s1_ops, vec!["session.unsubscribe", "session.subscribe"]);
    assert_eq!(conn.subs.lock().unwrap().get("s1").copied(), Some(10));
    assert_eq!(conn.subs.lock().unwrap().get("s2").copied(), Some(5));

    peer.abort();
}

#[tokio::test]
async fn resubscribe_list_retries_transient_error_once_and_emits_backlog() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (_dir, hub, events) = test_hub();
    add_ssh_host(&hub, "h1", 22).await;

    let (client_s, server_s) = tokio::io::duplex(16384);
    let (cr, cw) = tokio::io::split(client_s);
    let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
    let conn = hub.conn("h1");
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id: 1,
        config_ver: 0,
        rpc: rpc.clone(),
    });
    conn.subs.lock().unwrap().insert("s1".into(), 10);

    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts2 = attempts.clone();
    let peer = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(server_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = v["id"].clone();
            let n = attempts2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let resp = if n == 1 {
                serde_json::json!({
                    "id": id,
                    "error": { "code": yi_proto::error_codes::INTERNAL, "message": "temporary failure" }
                })
            } else {
                serde_json::json!({
                    "id": id,
                    "result": {
                        "events": [{ "seq": 11, "ts": 100, "kind": "turn_end" }],
                        "hasMore": false
                    }
                })
            };
            let _ = sw.write_all(format!("{resp}\n").as_bytes()).await;
            let _ = sw.flush().await;
        }
    });

    hub.resubscribe_list("h1", &conn, &rpc, vec![("s1".into(), 10)]).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let got = events.lock().unwrap().iter().any(|e| {
            e["method"] == "session.backlog"
                && e["params"]["sessionId"] == "s1"
                && e["params"]["events"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|ev| ev["seq"] == 11))
        });
        if got {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for retried session.backlog: {:?}",
            *events.lock().unwrap()
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(conn.subs.lock().unwrap().get("s1").copied(), Some(11));

    peer.abort();
}

#[tokio::test]
async fn resubscribe_list_delayed_retry_skips_when_backgrounded() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (_dir, hub, _events) = test_hub();
    add_ssh_host(&hub, "h1", 22).await;

    let (client_s, server_s) = tokio::io::duplex(16384);
    let (cr, cw) = tokio::io::split(client_s);
    let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
    let conn = hub.conn("h1");
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id: 1,
        config_ver: 0,
        rpc: rpc.clone(),
    });
    conn.subs.lock().unwrap().insert("s1".into(), 10);

    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts2 = attempts.clone();
    let peer = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(server_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = v["id"].clone();
            attempts2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let resp = serde_json::json!({
                "id": id,
                "error": { "code": yi_proto::error_codes::INTERNAL, "message": "temporary failure" }
            });
            let _ = sw.write_all(format!("{resp}\n").as_bytes()).await;
            let _ = sw.flush().await;
        }
    });

    hub.resubscribe_list("h1", &conn, &rpc, vec![("s1".into(), 10)]).await;
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Move app into background while the 1.5s retry timer is sleeping; retry must be skipped.
    hub.set_lifecycle_state(false, None);
    tokio::time::sleep(std::time::Duration::from_millis(1800)).await;
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

    peer.abort();
}

#[tokio::test]
async fn session_cache_commands_skip_local_enforce_settings_and_clean_on_host_delete() {
    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
    );

    // Add a remote SSH host (autoConnect=false so it doesn't try to dial)
    add_ssh_host(&hub, "ssh-cache-1", 22).await;

    // Default limit is 100 MiB
    let st = hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap();
    assert_eq!(st["maxMb"], 100);
    assert_eq!(st["sessionCount"], 0);

    // Local host puts are silently ignored
    let local_st = hub
        .call(
            "sessionCache.put",
            serde_json::json!({
                "hostId": "local",
                "sessionId": "s-local",
                "events": [{ "kind": "user_message", "seq": 1, "ts": 1000, "text": "hi" }],
                "contiguousSeq": 1
            }),
        )
        .await
        .unwrap();
    assert_eq!(local_st["sessionCount"], 0);
    let local_get = hub
        .call("sessionCache.get", serde_json::json!({ "hostId": "local", "sessionId": "s-local" }))
        .await
        .unwrap();
    assert_eq!(local_get["hit"], false);

    // Remote host put/get succeeds
    let put_st = hub
        .call(
            "sessionCache.put",
            serde_json::json!({
                "hostId": "ssh-cache-1",
                "sessionId": "s-1",
                "events": [{ "kind": "user_message", "seq": 1, "ts": 1000, "text": "hello remote" }],
                "userMessages": [{ "seq": 1, "ts": 1000, "text": "hello remote", "images": 0 }],
                "userMessagesLoaded": true,
                "contiguousSeq": 1,
                "clearSeq": 0,
                "hasMore": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(put_st["sessionCount"], 1);
    assert!(put_st["totalBytes"].as_u64().unwrap() > 0);

    let hit = hub
        .call("sessionCache.get", serde_json::json!({ "hostId": "ssh-cache-1", "sessionId": "s-1" }))
        .await
        .unwrap();
    assert_eq!(hit["hit"], true);
    assert_eq!(hit["snapshot"]["contiguousSeq"], 1);
    assert_eq!(hit["snapshot"]["events"][0]["text"], "hello remote");

    // Deleting the host clears its cached sessions
    hub.call("hosts.delete", serde_json::json!({ "id": "ssh-cache-1" }))
        .await
        .unwrap();
    let after_del = hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap();
    assert_eq!(after_del["sessionCount"], 0);

    // Put another entry and then disable cache via client.setSettings -> immediately wipes
    hub.call(
        "sessionCache.put",
        serde_json::json!({
            "hostId": "ssh-other",
            "sessionId": "s-2",
            "events": [{ "kind": "user_message", "seq": 1, "ts": 1000, "text": "bye" }],
            "contiguousSeq": 1
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap()["sessionCount"],
        1
    );
    hub.call(
        "client.setSettings",
        serde_json::json!({ "settings": { "sessionCache": { "maxMb": 0 } } }),
    )
    .await
    .unwrap();
    let after_off = hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap();
    assert_eq!(after_off["maxMb"], 0);
    assert_eq!(after_off["sessionCount"], 0);
    assert_eq!(after_off["totalBytes"], 0);
}

#[test]
fn open_url_blocks_encoded_mailto_attach_and_shell_metachars() {
    use super::is_safe_open_url;
    assert!(is_safe_open_url("https://example.com/docs?q=a+b#top"));
    assert!(is_safe_open_url("http://127.0.0.1:3001/path"));
    assert!(is_safe_open_url("mailto:user@example.com"));
    assert!(is_safe_open_url(
        "mailto:user@example.com?subject=Hello%20World&body=Line1%0ALine2%20https%3A%2F%2Fexample.com%3Fid%3D1%26x%3D2"
    ));
    assert!(!is_safe_open_url("mailto:user@example.com?attach=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?%61ttach=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?%2561ttach=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?%25252561ttach=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?%41TTACHMENT=/etc/passwd"));
    assert!(!is_safe_open_url("mailto:user@example.com?subject=hi;attach=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?subject=hi?attach=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?%61ttach%3dC:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?subject=hi%26attach=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?subject=hi%26%61ttach%3dC:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?attach%00=C:/Windows/win.ini"));
    assert!(!is_safe_open_url("mailto:user@example.com?subject=hi%00"));
    assert!(!is_safe_open_url("mailto:user@example.com?x-custom=evil"));
    assert!(!is_safe_open_url("https://example.com \"calc\""));
    assert!(!is_safe_open_url("https://example.com\\evil"));
    assert!(!is_safe_open_url("file:///etc/passwd"));
}

#[tokio::test]
async fn v2_client_compat_with_v1_daemon_covers_downgrade_bulk_backlog_notifications_and_cache() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let emitted_sink = emitted.clone();
    let hub = super::ClientHub::new(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(move |ev| emitted_sink.lock().unwrap().push(ev)),
    );
    add_ssh_host(&hub, "v1", 22).await;
    let conn = hub.conn("v1");

    // 1. Seed a legacy v1 hello snapshot on HostConn (protocol: 1) and verify normalization.
    let v1_hello = crate::compat::normalize_hello(serde_json::json!({
        "protocol": 1,
        "daemonVersion": "0.9.0",
        "tools": [
            {
                "kind": "claude",
                "available": true,
                "path": "/bin/claude",
                "version": "1.0.0",
                "oauthIsolation": "isolated",
                "accountCount": 2,
                "activeAccountId": "acc-1",
                "activeAccountLabel": "Work"
            }
        ],
        "acpAgents": [
            {"id": "copilot", "name": "Copilot", "enabled": true, "available": true, "path": "/bin/copilot"}
        ]
    }));
    assert_eq!(v1_hello["agents"].as_array().unwrap().len(), 2);
    assert_eq!(v1_hello["agents"][0]["accountCount"], 2);
    assert_eq!(v1_hello["agents"][0]["activeAccountId"], "acc-1");
    assert_eq!(v1_hello["agents"][0]["activeAccountLabel"], "Work");
    assert_eq!(v1_hello["agents"][0]["oauthIsolation"], "isolated");
    assert_eq!(v1_hello["agents"][1]["id"], "acp:copilot");
    conn.protocol_version.store(1, std::sync::atomic::Ordering::SeqCst);
    *conn.status.lock().unwrap() = serde_json::json!({
        "status": "connected",
        "hello": v1_hello,
    });

    // 2. Attach mock v1 main RPC + bulk RPC channels.
    let (main_c, main_s) = tokio::io::duplex(16384);
    let (mr, mw) = tokio::io::split(main_c);
    let hub_notify = hub.clone();
    let conn_notify = conn.clone();
    let main_rpc = crate::rpc::RpcConn::start(
        mr,
        mw,
        std::sync::Arc::new(move |n| hub_notify.on_notify("v1", &conn_notify, n)),
    );
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id: 1,
        config_ver: 0,
        rpc: main_rpc.clone(),
    });

    let (bulk_c, bulk_s) = tokio::io::duplex(16384);
    let (br, bw) = tokio::io::split(bulk_c);
    let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
    *conn.bulk.lock().await = super::Bulk {
        conn_id: 1,
        cmd: None,
        local: false,
        rpc: Some(bulk_rpc),
        ..super::Bulk::default()
    };

    let seen_main = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let seen_main_srv = seen_main.clone();
    let main_srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(main_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            seen_main_srv.lock().unwrap().push((req.method.clone(), req.params.clone()));
            let result = match req.method.as_str() {
                "tools.detect" => serde_json::json!([
                    {"kind": "claude", "available": true, "path": "/bin/claude", "version": "2.0.0"}
                ]),
                "acp.agents" => serde_json::json!([
                    {"id": "copilot", "name": "Copilot", "enabled": true, "available": true}
                ]),
                "session.create" => serde_json::json!({
                    "id": "s1",
                    "tool": req.params["tool"],
                    "acpAgentId": req.params["acpAgentId"]
                }),
                "tools.accounts.list" => serde_json::json!({
                    "tools": [{"tool": "codex", "accounts": [{"id": "a1", "tool": "codex"}]}]
                }),
                "session.subscribe" => serde_json::json!({
                    "info": {"id": "s1", "tool": "acp", "acpAgentId": "copilot"},
                    "events": [{"seq": 2, "kind": "handoff", "tool": "acp", "acpAgentId": "gemini"}]
                }),
                _ => serde_json::json!({}),
            };
            let resp = serde_json::json!({"id": req.id, "result": result});
            sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
            // After session.subscribe, push a legacy `acp.agentsUpdated` and `session.event` handoff
            if req.method == "session.subscribe" {
                let n1 = serde_json::json!({
                    "method": "acp.agentsUpdated",
                    "params": {"agents": [{"id": "gemini", "name": "Gemini", "enabled": true, "available": true}]}
                });
                let n2 = serde_json::json!({
                    "method": "session.event",
                    "params": {"sessionId": "s1", "event": {"seq": 3, "kind": "handoff", "tool": "acp", "acpAgentId": "gemini"}}
                });
                sw.write_all(format!("{n1}\n{n2}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        }
    });

    let bulk_srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(bulk_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            let result = match req.method.as_str() {
                "session.history" => serde_json::json!({
                    "events": [{"seq": 1, "kind": "handoff", "tool": "acp", "acpAgentId": "copilot"}],
                    "hasMore": false
                }),
                "session.taskEvents" => serde_json::json!({
                    "taskId": "t1",
                    "tool": "claude",
                    "events": [{"seq": 1, "kind": "handoff", "tool": "codex"}]
                }),
                _ => serde_json::json!({}),
            };
            let resp = serde_json::json!({"id": req.id, "result": result});
            sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        }
    });

    // 3. Compound `agents.detect` -> calls v1 `tools.detect` + `acp.agents` and updates hello.agents.
    let detected = hub.rpc("v1", "agents.detect", serde_json::json!({})).await.unwrap();
    assert_eq!(detected.as_array().unwrap().len(), 2);
    assert_eq!(detected[0]["version"], "2.0.0");
    assert_eq!(detected[1]["id"], "acp:copilot");
    assert_eq!(conn.status.lock().unwrap()["hello"]["agents"][0]["version"], "2.0.0");

    // 4. `session.create` with v2 `agent: "acp:copilot"` -> downgrades to `tool: "acp", acpAgentId: "copilot"` & normalizes response.
    let created = hub
        .rpc("v1", "session.create", serde_json::json!({"agent": "acp:copilot", "cwd": "/tmp"}))
        .await
        .unwrap();
    assert_eq!(created["agent"], "acp:copilot");
    let create_call = seen_main
        .lock()
        .unwrap()
        .iter()
        .find(|(m, _)| m == "session.create")
        .unwrap()
        .1
        .clone();
    assert_eq!(create_call["tool"], "acp");
    assert_eq!(create_call["acpAgentId"], "copilot");

    // 5. `agents.accounts.list` -> downgrades to `tools.accounts.list` & injects `authSchema`.
    let accounts = hub.rpc("v1", "agents.accounts.list", serde_json::json!({})).await.unwrap();
    assert_eq!(accounts["agents"][0]["agent"], "codex");
    assert_eq!(accounts["agents"][0]["authSchema"]["supportsConvert"], true);

    // 5b. `agents.commands` -> v1 daemons have no pre-session commands RPC; returns `[]` locally without wire roundtrip.
    let pre_cmds_count = seen_main.lock().unwrap().len();
    let pre_cmds = hub
        .rpc(
            "v1",
            yi_proto::methods::AGENTS_COMMANDS,
            serde_json::json!({"agent": "claude", "cwd": "/tmp", "mode": "structured"}),
        )
        .await
        .unwrap();
    assert_eq!(pre_cmds, serde_json::json!([]));
    assert_eq!(seen_main.lock().unwrap().len(), pre_cmds_count);

    // 6. Bulk RPC channels (`session.history`, `session.taskEvents`) normalize v1 payloads too!
    let hist = hub
        .rpc("v1", "session.history", serde_json::json!({"sessionId": "s1", "beforeSeq": 10, "limit": 20}))
        .await
        .unwrap();
    assert_eq!(hist["events"][0]["agent"], "acp:copilot");
    let task_ev = hub
        .rpc("v1", "session.taskEvents", serde_json::json!({"sessionId": "s1", "taskId": "t1"}))
        .await
        .unwrap();
    assert_eq!(task_ev["agent"], "claude");
    assert_eq!(task_ev["events"][0]["agent"], "codex");

    // 7. `session.subscribe` + live notifications (`acp.agentsUpdated` -> `agents.updated`, `session.event` handoff) + `session.backlog`.
    let sub = hub
        .rpc("v1", "session.subscribe", serde_json::json!({"sessionId": "s1", "sinceSeq": 0}))
        .await
        .unwrap();
    assert_eq!(sub["info"]["agent"], "acp:copilot");
    assert_eq!(sub["events"][0]["agent"], "acp:gemini");

    // Wait briefly for the 2 pushed notifications to be processed by `on_notify`.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    {
        let evs = emitted.lock().unwrap();
        let updated = evs.iter().find(|e| e["method"] == "agents.updated").expect("agents.updated emitted");
        assert_eq!(updated["params"]["agents"][1]["id"], "acp:gemini");
        let handoff_ev = evs
            .iter()
            .find(|e| e["method"] == "session.event" && e["params"]["event"]["seq"] == 3)
            .expect("session.event handoff emitted");
        assert_eq!(handoff_ev["params"]["event"]["agent"], "acp:gemini");
    }
    assert_eq!(conn.status.lock().unwrap()["hello"]["agents"][1]["id"], "acp:gemini");

    // Verify reconnect `session.backlog` normalization too.
    let retry = hub.resubscribe_once("v1", &conn, &main_rpc, vec![("s1".into(), 0)]).await;
    assert!(retry.is_empty());
    {
        let evs = emitted.lock().unwrap();
        let backlog = evs.iter().find(|e| e["method"] == "session.backlog").expect("session.backlog emitted");
        assert_eq!(backlog["params"]["info"]["agent"], "acp:copilot");
        assert_eq!(backlog["params"]["events"][0]["agent"], "acp:gemini");
    }

    // 8. Offline `SessionCache` v1 snapshot read upgrade.
    hub.call(
        "sessionCache.put",
        serde_json::json!({
            "hostId": "v1",
            "sessionId": "s1",
            "events": [{"seq": 1, "ts": 1000, "kind": "handoff", "tool": "acp", "acpAgentId": "copilot"}],
            "userMessages": [],
            "userMessagesLoaded": true,
            "contiguousSeq": 1,
            "clearSeq": 0,
            "hasMore": false,
            "cachedAt": 1000
        }),
    )
    .await
    .unwrap();
    let cached = hub
        .call("sessionCache.get", serde_json::json!({"hostId": "v1", "sessionId": "s1"}))
        .await
        .unwrap();
    assert_eq!(cached["hit"], true);
    assert_eq!(cached["snapshot"]["events"][0]["agent"], "acp:copilot");

    main_rpc.close();
    let _ = main_srv.await;
    bulk_srv.abort();
}

#[tokio::test]
async fn v2_client_detects_protocol_2_without_downgrading_or_stripping_agent_fields() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new(
        dir.path().to_path_buf(),
        None,
        false,
        std::sync::Arc::new(|_| {}),
    );
    add_ssh_host(&hub, "v2", 22).await;
    let conn = hub.conn("v2");

    // Seed a real v2 hello snapshot using the actual wire field `"protocol": 2` (NOT `"protocolVersion"`).
    // Leave `conn.protocol_version` at 0 to exercise the status["hello"]["protocol"] fallback path too.
    let v2_hello = crate::compat::normalize_hello(serde_json::json!({
        "protocol": 2,
        "daemonVersion": "0.10.0",
        "agents": [
            {
                "id": "claude",
                "displayName": "Claude Code",
                "custom": false,
                "enabled": true,
                "available": true,
                "accountCount": 3,
                "activeAccountId": "acc-work",
                "activeAccountLabel": "Work",
                "capabilities": {"bypassRestart": "onEnter"}
            },
            {
                "id": "acp:copilot",
                "displayName": "Copilot",
                "custom": true,
                "enabled": true,
                "available": true,
                "capabilities": {"bypassRestart": "onToggle"}
            }
        ],
        "tools": []
    }));
    *conn.status.lock().unwrap() = serde_json::json!({
        "status": "connected",
        "hello": v2_hello,
    });

    let (main_c, main_s) = tokio::io::duplex(16384);
    let (mr, mw) = tokio::io::split(main_c);
    let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
        conn_id: 1,
        config_ver: 0,
        rpc: main_rpc.clone(),
    });

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_srv = seen.clone();
    let srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(main_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            seen_srv.lock().unwrap().push(req.method.clone());
            let result = match req.method.as_str() {
                "agents.detect" => serde_json::json!([
                    {
                        "id": "claude",
                        "displayName": "Claude Code",
                        "custom": false,
                        "enabled": true,
                        "available": true,
                        "accountCount": 3,
                        "activeAccountId": "acc-work",
                        "activeAccountLabel": "Work",
                        "capabilities": {"bypassRestart": "onEnter"}
                    },
                    {
                        "id": "acp:copilot",
                        "displayName": "Copilot",
                        "custom": true,
                        "enabled": true,
                        "available": true,
                        "capabilities": {"bypassRestart": "onToggle"}
                    }
                ]),
                _ => serde_json::json!({}),
            };
            let resp = serde_json::json!({"id": req.id, "result": result});
            sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        }
    });

    // Must send v2 `agents.detect` directly (never downgrade to `tools.detect` / `acp.agents`)
    // and preserve full v2 metadata verbatim.
    let detected = hub.rpc("v2", "agents.detect", serde_json::json!({})).await.unwrap();
    assert_eq!(seen.lock().unwrap().as_slice(), &["agents.detect"]);
    assert_eq!(detected[0]["accountCount"], 3);
    assert_eq!(detected[0]["activeAccountId"], "acc-work");
    assert_eq!(detected[0]["activeAccountLabel"], "Work");
    assert_eq!(detected[1]["capabilities"]["bypassRestart"], "onToggle");
    // Cached `hello.tools` and `hello.acpAgents` must stay synced with `hello.agents`
    // so `hosts.list` never rolls back newly detected built-ins or custom ACP agents.
    {
        let st = conn.status.lock().unwrap();
        let tools = st["hello"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["kind"] == "claude" && t["available"] == true && t["accountCount"] == 3));
        let acps = st["hello"]["acpAgents"].as_array().unwrap();
        assert_eq!(acps.len(), 1);
        assert_eq!(acps[0]["id"], "copilot");
    }

    main_rpc.close();
    let _ = srv.await;
}

#[test]
fn late_agents_latest_snapshot_does_not_overwrite_newer_agents_updated() {
    let conn = super::HostConn::default();
    *conn.status.lock().unwrap() = serde_json::json!({
        "status": "connected",
        "hello": {
            "protocol": 2,
            "tools": [{"kind": "claude", "available": true}],
            "acpAgents": [],
            "agents": [{"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true}]
        }
    });
    let ver_before = conn.bump_agents_ver();

    // While `agents.latest` is in flight, `agents.updated` arrives with a newly added custom ACP agent.
    {
        let mut st = conn.status.lock().unwrap();
        st["hello"]["agents"] = serde_json::json!([
            {"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true},
            {"id": "acp:newone", "displayName": "New One", "custom": true, "enabled": true, "available": true}
        ]);
        crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
        conn.bump_agents_ver();
    }

    // Now the stale `agents.latest` response arrives carrying only `claude`.
    let mut stale_resp = serde_json::json!({
        "agents": {"claude": {"latest": "2.4.0"}},
        "tools": {"claude": {"latest": "2.4.0"}},
        "jobs": {},
        "agentsInfo": [{"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true}],
        "info": [{"kind": "claude", "available": true}]
    });
    assert!(!conn.apply_latest_agents_snapshot(ver_before, &mut stale_resp));
    // Version metadata stays intact, but stale `agentsInfo`/`info` are stripped.
    assert_eq!(stale_resp["agents"]["claude"]["latest"], "2.4.0");
    assert!(stale_resp.get("agentsInfo").is_none());
    assert!(stale_resp.get("info").is_none());
    // Cached `hello.agents` & `hello.acpAgents` still have `acp:newone`.
    let st = conn.status.lock().unwrap();
    assert_eq!(st["hello"]["agents"].as_array().unwrap().len(), 2);
    assert_eq!(st["hello"]["acpAgents"][0]["id"], "newone");
    drop(st);

    // When no concurrent update occurred, `agents.latest` DOES apply its fresh snapshot.
    let ver_fresh = conn.agents_ver.load(std::sync::atomic::Ordering::SeqCst);
    let mut fresh_resp = serde_json::json!({
        "agents": {"claude": {"latest": "2.4.0"}},
        "agentsInfo": [
            {"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true, "version": "2.4.0"},
            {"id": "acp:newone", "displayName": "New One", "custom": true, "enabled": true, "available": true}
        ]
    });
    assert!(conn.apply_latest_agents_snapshot(ver_fresh, &mut fresh_resp));
    assert!(fresh_resp.get("agentsInfo").is_some());
    assert_eq!(conn.status.lock().unwrap()["hello"]["agents"][0]["version"], "2.4.0");
}

#[test]
fn upload_progress_resets_on_fallback_upload() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let last_pct = AtomicU64::new(0);
    let last_total = AtomicU64::new(0);

    // First (.gz) upload: 8 MiB total
    assert!(super::should_report_upload_progress(&last_pct, &last_total, 100_000, 8_000_000));
    assert!(!super::should_report_upload_progress(&last_pct, &last_total, 200_000, 8_000_000));
    assert!(super::should_report_upload_progress(&last_pct, &last_total, 8_000_000, 8_000_000));
    assert_eq!(last_pct.load(Ordering::Relaxed), 100);

    // Fallback raw upload (20 MiB total) starts from 0% and must immediately reset progress.
    assert!(super::should_report_upload_progress(&last_pct, &last_total, 128_000, 20_000_000));
    assert_eq!(last_pct.load(Ordering::Relaxed), 0);
    assert!(!super::should_report_upload_progress(&last_pct, &last_total, 400_000, 20_000_000));
    assert!(super::should_report_upload_progress(&last_pct, &last_total, 1_000_000, 20_000_000));
    assert_eq!(last_pct.load(Ordering::Relaxed), 5);
    assert!(super::should_report_upload_progress(&last_pct, &last_total, 20_000_000, 20_000_000));

    // Even with an identical total size, a lower percentage triggers reset.
    assert!(super::should_report_upload_progress(&last_pct, &last_total, 200_000, 20_000_000));
    assert_eq!(last_pct.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn local_subscribe_uses_single_main_rpc_without_bulk_split() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
    let conn = hub.conn("local");
    conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

    let (main_c, main_s) = tokio::io::duplex(16384);
    let (mr, mw) = tokio::io::split(main_c);
    let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

    let (bulk_c, _bulk_s) = tokio::io::duplex(16384);
    let (br, bw) = tokio::io::split(bulk_c);
    let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
    *conn.bulk.lock().await = super::Bulk {
        conn_id: 1,
        cmd: None,
        local: true,
        rpc: Some(bulk_rpc),
        ..super::Bulk::default()
    };

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let seen_srv = seen.clone();
    let main_srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(main_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        if let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            seen_srv.lock().unwrap().push((req.method.clone(), req.params.clone()));
            let resp = serde_json::json!({
                "id": req.id,
                "result": {
                    "info": {"id": "s1", "lastSeq": 3, "agent": "claude", "tool": "claude"},
                    "events": [
                        {"seq": 1, "ts": 10, "kind": "user_message", "text": "a"},
                        {"seq": 2, "ts": 20, "kind": "assistant_text", "id": "m1", "text": "b"},
                        {"seq": 3, "ts": 30, "kind": "turn_end"}
                    ],
                    "hasMore": false
                }
            });
            sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        }
    });

    let raw = hub
        .call_raw("rpc", serde_json::json!({"id": "local", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
        .await
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["events"].as_array().unwrap().len(), 3);
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "session.subscribe");
    assert_eq!(calls[0].1["tail"], 200);
    assert_eq!(conn.subs.lock().unwrap().get("s1").copied(), Some(3));
    main_srv.await.unwrap();
}

#[tokio::test]
async fn ssh_v2_concurrent_subscribe_fast_path_delta_and_rewind_skew() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    async fn run_case(
        sub_last_seq: i64,
        concurrent_hist_seqs: Vec<i64>,
        delta_events: Vec<serde_json::Value>,
        refetch_seqs: Vec<i64>,
    ) -> (serde_json::Value, Vec<(String, serde_json::Value)>, Vec<(String, serde_json::Value)>) {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
        add_ssh_host(&hub, "ssh1", 22).await;
        let conn = hub.conn("ssh1");
        conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

        let (main_c, main_s) = tokio::io::duplex(32768);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

        let (bulk_c, bulk_s) = tokio::io::duplex(32768);
        let (br, bw) = tokio::io::split(bulk_c);
        let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: false,
            rpc: Some(bulk_rpc),
            ..super::Bulk::default()
        };

        let main_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bulk_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mc = main_calls.clone();
        let bc = bulk_calls.clone();

        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                mc.lock().unwrap().push((req.method.clone(), req.params.clone()));
                let result = if req.params["sinceSeq"].as_i64().unwrap_or(0) > 0 {
                    serde_json::json!({
                        "info": {"id": "s1", "lastSeq": sub_last_seq},
                        "events": delta_events,
                        "serverNow": 2000
                    })
                } else {
                    serde_json::json!({
                        "info": {"id": "s1", "lastSeq": sub_last_seq},
                        "events": [],
                        "hasMore": sub_last_seq > 0,
                        "serverNow": 1000
                    })
                };
                let resp = serde_json::json!({"id": req.id, "result": result});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let bulk_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(bulk_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                bc.lock().unwrap().push((req.method.clone(), req.params.clone()));
                let seqs = if req.params.get("beforeSeq").is_some() {
                    &refetch_seqs
                } else {
                    &concurrent_hist_seqs
                };
                let events: Vec<serde_json::Value> = seqs
                    .iter()
                    .map(|&s| serde_json::json!({"seq": s, "ts": s * 10, "kind": "user_message", "text": format!("m{s}")}))
                    .collect();
                let resp = serde_json::json!({"id": req.id, "result": {"events": events, "hasMore": false}});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let raw = hub
            .call_raw("rpc", serde_json::json!({"id": "ssh1", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        main_rpc.close();
        main_srv.abort();
        bulk_srv.abort();
        let m = main_calls.lock().unwrap().clone();
        let b = bulk_calls.lock().unwrap().clone();
        (parsed, m, b)
    }

    // Case A: exact match -> 1 RTT (1 subscribe(tail: 0) + 1 history(limit: 200), zero extra calls).
    let (res_a, main_a, bulk_a) = run_case(5, vec![3, 4, 5], vec![], vec![]).await;
    assert_eq!(main_a.len(), 1);
    assert_eq!(main_a[0].1["tail"], 0);
    assert_eq!(bulk_a.len(), 1);
    assert!(bulk_a[0].1.get("beforeSeq").is_none());
    let seqs_a: Vec<i64> = res_a["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_a, vec![3, 4, 5]);

    // Case B: forward delta (new event seq 6 arrived between concurrent history & subscribe).
    let (res_b, main_b, bulk_b) = run_case(
        6,
        vec![3, 4, 5],
        vec![serde_json::json!({"seq": 6, "ts": 60, "kind": "assistant_text", "id": "a6", "text": "hi"})],
        vec![],
    )
    .await;
    assert_eq!(main_b.len(), 2);
    assert_eq!(main_b[1].1["sinceSeq"], 5);
    assert_eq!(bulk_b.len(), 1);
    let seqs_b: Vec<i64> = res_b["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_b, vec![3, 4, 5, 6]);

    // Case C1: harmless live-append reverse skew (`hist_max 6 > anchor 4`, non-destructive events) ->
    // trims trailing events > anchor in 1 RTT without re-downloading over SSH.
    let (res_c1, _main_c1, bulk_c1) = run_case(4, vec![3, 4, 5, 6], vec![], vec![3, 4]).await;
    assert_eq!(bulk_c1.len(), 1);
    let seqs_c1: Vec<i64> = res_c1["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_c1, vec![3, 4]);

    // Case C2: reverse skew where `anchor` is missing (e.g. truncated/rewound) -> discards & refetches anchored at `beforeSeq: 5`.
    let (res_c2, _main_c2, bulk_c2) = run_case(4, vec![5, 6], vec![], vec![3, 4]).await;
    assert_eq!(bulk_c2.len(), 2);
    assert_eq!(bulk_c2[1].1["beforeSeq"], 5);
    let seqs_c2: Vec<i64> = res_c2["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_c2, vec![3, 4]);

    // Case D: forward delta contains `rewound` marker -> discards concurrent history, still refreshes
    // metadata (`serverNow`) from the delta response, and refetches cleanly.
    let (res_d, _main_d, bulk_d) = run_case(
        7,
        vec![1, 2, 3, 4, 5, 6],
        vec![serde_json::json!({"seq": 7, "ts": 70, "kind": "rewound", "toSeq": 3, "turn": 1})],
        vec![1, 2, 7],
    )
    .await;
    assert_eq!(bulk_d.len(), 2);
    assert_eq!(bulk_d[1].1["beforeSeq"], 8);
    assert_eq!(res_d["serverNow"], 2000);
    let seqs_d: Vec<i64> = res_d["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_d, vec![1, 2, 7]);
}

#[tokio::test]
async fn ssh_v2_subscribe_syncs_mode_switch_on_delta_and_recovers_when_anchor_zero_bulk_fails() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    // 1. Mode switch (Structured -> Terminal) + delta invalidation updates `info`, clears `live`, sets `terminal`,
    //    and includes `delta_env.info.lastSeq` in `refetch_anchor`.
    {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
        add_ssh_host(&hub, "ssh-mode", 22).await;
        let conn = hub.conn("ssh-mode");
        conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

        let (main_c, main_s) = tokio::io::duplex(32768);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

        let (bulk_c, bulk_s) = tokio::io::duplex(32768);
        let (br, bw) = tokio::io::split(bulk_c);
        let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: false,
            rpc: Some(bulk_rpc),
            ..super::Bulk::default()
        };

        let bulk_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bc = bulk_calls.clone();

        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                let result = if req.params["sinceSeq"].as_i64().unwrap_or(0) > 0 {
                    serde_json::json!({
                        "info": {"id": "s1", "mode": "terminal", "lastSeq": 9},
                        "events": [{"seq": 7, "ts": 70, "kind": "cleared"}],
                        "serverNow": 2222,
                        "terminal": "dGVybQ=="
                    })
                } else {
                    serde_json::json!({
                        "info": {"id": "s1", "mode": "structured", "lastSeq": 7},
                        "events": [],
                        "hasMore": true,
                        "serverNow": 1111,
                        "live": {"text": "stale"}
                    })
                };
                let resp = serde_json::json!({"id": req.id, "result": result});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let bulk_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(bulk_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                bc.lock().unwrap().push(req.params.clone());
                let resp = if req.params.get("beforeSeq").is_some() {
                    serde_json::json!({"id": req.id, "result": {"events": [{"seq": 9, "ts": 90, "kind": "user_message", "text": "after"}], "hasMore": false, "maxSeq": 9}})
                } else {
                    serde_json::json!({"id": req.id, "result": {"events": [{"seq": 5, "ts": 50, "kind": "user_message", "text": "old"}], "hasMore": false, "maxSeq": 5}})
                };
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let raw = hub
            .call_raw("rpc", serde_json::json!({"id": "ssh-mode", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        main_rpc.close();
        main_srv.abort();
        bulk_srv.abort();

        let b = bulk_calls.lock().unwrap().clone();
        assert_eq!(b.len(), 2);
        // `delta_env.info.lastSeq` (9) must advance `refetch_anchor` so `beforeSeq` is 10.
        assert_eq!(b[1]["beforeSeq"], 10);
        assert_eq!(parsed["info"]["mode"], "terminal");
        assert_eq!(parsed["serverNow"], 2222);
        assert_eq!(parsed["terminal"], "dGVybQ==");
        assert!(parsed.get("live").is_none());
        assert_eq!(parsed["events"][0]["seq"], 9);
    }

    // 2. When `info.lastSeq` is missing (anchor == 0), `hasMore == true`, and concurrent bulk history
    //    drops, `subscribe_raw` must fall back to refetching `session.history` without `beforeSeq` on main.
    {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
        add_ssh_host(&hub, "ssh-zero", 22).await;
        let conn = hub.conn("ssh-zero");
        conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

        let (main_c, main_s) = tokio::io::duplex(32768);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

        let (bulk_c, bulk_s) = tokio::io::duplex(4096);
        let (br, bw) = tokio::io::split(bulk_c);
        let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: false,
            rpc: Some(bulk_rpc),
            ..super::Bulk::default()
        };

        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                let result = if req.method == "session.subscribe" {
                    serde_json::json!({
                        "info": {"id": "s1"},
                        "events": [],
                        "hasMore": true,
                        "serverNow": 3000
                    })
                } else {
                    assert_eq!(req.method, "session.history");
                    assert!(req.params.get("beforeSeq").is_none());
                    serde_json::json!({
                        "events": [{"seq": 12, "ts": 120, "kind": "user_message", "text": "recovered"}],
                        "hasMore": false,
                        "maxSeq": 12
                    })
                };
                let resp = serde_json::json!({"id": req.id, "result": result});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        // Drop bulk server immediately so the concurrent `session.history` call fails with disconnect.
        drop(bulk_s);

        let raw = hub
            .call_raw("rpc", serde_json::json!({"id": "ssh-zero", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        main_rpc.close();
        main_srv.abort();

        assert_eq!(parsed["events"][0]["seq"], 12);
        assert_eq!(parsed["events"][0]["text"], "recovered");
        assert_eq!(parsed["hasMore"], false);
    }
}

#[tokio::test]
async fn bulk_lane_negative_cache_falls_back_to_main_immediately() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
    add_ssh_host(&hub, "ssh-max", 22).await;
    let conn = hub.conn("ssh-max");
    conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

    let (main_c, main_s) = tokio::io::duplex(16384);
    let (mr, mw) = tokio::io::split(main_c);
    let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });
    *conn.bulk.lock().await = super::Bulk {
        conn_id: 1,
        cmd: Some("exec yi-agentd bridge".into()),
        local: false,
        rpc: None,
        io_rpc: None,
        session_disabled: true,
        io_disabled: true,
    };

    let main_srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(main_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        if let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            let resp = serde_json::json!({"id": req.id, "result": {"events": [], "hasMore": false}});
            sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        }
    });

    assert!(hub.bulk_rpc(&conn, super::BulkLane::Session).await.is_none());
    assert!(hub.bulk_rpc(&conn, super::BulkLane::Io).await.is_none());
    let raw = hub
        .call_raw("rpc", serde_json::json!({"id": "ssh-max", "method": "session.history", "params": {"sessionId": "s1"}}))
        .await
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["hasMore"], false);
    main_srv.await.unwrap();
}

#[test]
fn fast_subscribe_and_history_helpers_handle_utf8_boundaries() {
    let utf8 = "\u{4e2d}\u{6587}\u{6d4b}\u{8bd5}\u{1f680}".repeat(30);
    // History payload with multi-byte UTF-8 right across the 64-byte tail window.
    let hist = format!(
        "{{\"events\":[{{\"seq\":41,\"ts\":1,\"kind\":\"assistant_text\",\"text\":\"{utf8}\"}}],\"hasMore\":true,\"maxSeq\":41}}"
    );
    let (events_slice, has_more, max_seq) =
        super::split_history_fast(&hist).expect("split_history_fast should match");
    assert!(has_more);
    assert_eq!(max_seq, 41);
    let parsed_events: serde_json::Value = serde_json::from_str(events_slice).unwrap();
    assert_eq!(parsed_events[0]["text"].as_str(), Some(utf8.as_str()));

    // Subscribe payload with multi-byte UTF-8 right across the 48/128-byte tail windows.
    let sub_raw = format!(
        "{{\"info\":{{\"id\":\"s1\",\"lastSeq\":41}},\"events\":[],\"hasMore\":true,\"serverNow\":123,\"live\":{{\"text\":\"{utf8}\"}},\"maxSeq\":41}}"
    );
    assert_eq!(super::try_extract_subscribe_tail_meta(&sub_raw), Some((41, false)));

    let sub_env: super::SubscribeRawEnvelope = serde_json::from_str(&sub_raw).unwrap();
    let merged = super::build_merged_subscribe_json(&sub_env, events_slice, has_more, max_seq);
    let merged_val: serde_json::Value = serde_json::from_str(&merged).unwrap();
    assert_eq!(merged_val["events"][0]["seq"], 41);
    assert_eq!(merged_val["hasMore"], true);
    assert_eq!(merged_val["maxSeq"], 41);
    assert_eq!(merged_val["live"]["text"].as_str(), Some(utf8.as_str()));

    // Nested `"reset":true` inside an event body near the tail must NOT false-positive top-level `reset`.
    let nested_reset = r#"{"info":{"id":"s1"},"events":[{"seq":9,"ts":1,"kind":"tool_call","input":{"reset":true}}],"serverNow":1,"live":{},"maxSeq":9}"#;
    assert_eq!(super::try_extract_subscribe_tail_meta(nested_reset), Some((9, false)));

    // Top-level `reset: true` emitted by `build_merged_subscribe_json` must be detected even when `live` > 256 bytes.
    let reset_sub_raw = format!(
        "{{\"info\":{{\"id\":\"s1\"}},\"events\":[],\"reset\":true,\"serverNow\":123,\"live\":{{\"text\":\"{}\"}},\"maxSeq\":41}}",
        "a".repeat(512)
    );
    let reset_sub_env: super::SubscribeRawEnvelope = serde_json::from_str(&reset_sub_raw).unwrap();
    let merged_reset = super::build_merged_subscribe_json(&reset_sub_env, events_slice, false, 41);
    assert_eq!(super::try_extract_subscribe_tail_meta(&merged_reset), Some((41, true)));

    // `split_history_fast_with_since` parses echoed `sinceSeq` and `build_merged_subscribe_json_with_append`
    // splices forward deltas without re-parsing the base history slice.
    let since_hist = format!(
        "{{\"events\":[{{\"seq\":41,\"ts\":1,\"kind\":\"assistant_text\",\"text\":\"{utf8}\"}}],\"sinceSeq\":40,\"hasMore\":false,\"maxSeq\":41}}"
    );
    let (s_slice, s_echo, s_more, s_max) =
        super::rpc::split_history_fast_with_since(&since_hist).expect("sinceSeq history should match");
    assert_eq!(s_echo, Some(40));
    assert!(!s_more);
    assert_eq!(s_max, 41);
    let extra_ev = serde_json::value::RawValue::from_string(
        r#"{"seq":42,"ts":2,"kind":"turn_end"}"#.to_string(),
    )
    .unwrap();
    let spliced = super::rpc::build_merged_subscribe_json_with_append(
        &sub_env,
        s_slice,
        &[extra_ev],
        None,
        42,
    );
    let spliced_val: serde_json::Value = serde_json::from_str(&spliced).unwrap();
    assert!(spliced_val.get("hasMore").is_none());
    assert_eq!(spliced_val["events"].as_array().unwrap().len(), 2);
    assert_eq!(spliced_val["events"][1]["seq"], 42);
    assert_eq!(super::try_extract_subscribe_tail_meta(&spliced), Some((42, false)));
}

#[tokio::test]
async fn ssh_v2_catchup_offloads_large_delta_to_bulk_and_handles_old_daemons() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[derive(Clone, Copy)]
    enum BulkMode {
        /// New v2 daemon echoing `sinceSeq` and returning exact range `(since, bulk_max]`.
        NewSince { bulk_max: i64, has_more: bool },
        /// Older v2 daemon ignoring `sinceSeq` and returning tail `[tail_start..=bulk_max]`.
        OldTail { tail_start: i64, bulk_max: i64 },
    }

    async fn run_catchup(
        since_seq: i64,
        expected_last_seq: i64,
        anchor: i64,
        bulk_mode: BulkMode,
    ) -> (
        serde_json::Value,
        Vec<(String, serde_json::Value)>,
        Vec<(String, serde_json::Value)>,
        Option<i64>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
        add_ssh_host(&hub, "ssh-cu", 22).await;
        let conn = hub.conn("ssh-cu");
        conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

        let (main_c, main_s) = tokio::io::duplex(65536);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

        let (bulk_c, bulk_s) = tokio::io::duplex(65536);
        let (br, bw) = tokio::io::split(bulk_c);
        let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: false,
            rpc: Some(bulk_rpc),
            ..super::Bulk::default()
        };

        let main_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bulk_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mc = main_calls.clone();
        let bc = bulk_calls.clone();

        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                // Client-internal hint must never leak onto the wire.
                assert!(req.params.get("expectedLastSeq").is_none(), "leaked expectedLastSeq: {}", req.params);
                mc.lock().unwrap().push((req.method.clone(), req.params.clone()));
                let req_since = req.params["sinceSeq"].as_i64().unwrap_or(0);
                let result = if req_since == 0 && req.params["tail"].as_u64() == Some(0) {
                    serde_json::json!({
                        "info": {"id": "s1", "lastSeq": anchor},
                        "events": [],
                        "hasMore": anchor > 0,
                        "serverNow": 5000,
                        "maxSeq": 0
                    })
                } else {
                    let events: Vec<serde_json::Value> = ((req_since + 1)..=anchor)
                        .map(|s| serde_json::json!({"seq": s, "ts": s * 10, "kind": "user_message", "text": format!("m{s}")}))
                        .collect();
                    let max_s = if events.is_empty() { 0 } else { anchor };
                    serde_json::json!({
                        "info": {"id": "s1", "lastSeq": anchor},
                        "events": events,
                        "serverNow": 5100,
                        "maxSeq": max_s
                    })
                };
                let resp = serde_json::json!({"id": req.id, "result": result});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let bulk_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(bulk_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                bc.lock().unwrap().push((req.method.clone(), req.params.clone()));
                let resp_line = match bulk_mode {
                    BulkMode::NewSince { bulk_max, has_more } => {
                        let s0 = req.params["sinceSeq"].as_i64().unwrap_or(0);
                        let events: Vec<serde_json::Value> = ((s0 + 1)..=bulk_max)
                            .map(|s| serde_json::json!({"seq": s, "ts": s * 10, "kind": "user_message", "text": format!("m{s}")}))
                            .collect();
                        let ev_json = serde_json::to_string(&events).unwrap();
                        format!(
                            "{{\"id\":{},\"result\":{{\"events\":{},\"sinceSeq\":{},\"hasMore\":{},\"maxSeq\":{}}}}}",
                            req.id, ev_json, s0, has_more, bulk_max
                        )
                    }
                    BulkMode::OldTail { tail_start, bulk_max } => {
                        let events: Vec<serde_json::Value> = (tail_start..=bulk_max)
                            .map(|s| serde_json::json!({"seq": s, "ts": s * 10, "kind": "user_message", "text": format!("m{s}")}))
                            .collect();
                        let ev_json = serde_json::to_string(&events).unwrap();
                        format!(
                            "{{\"id\":{},\"result\":{{\"events\":{},\"hasMore\":true,\"maxSeq\":{}}}}}",
                            req.id, ev_json, bulk_max
                        )
                    }
                };
                sw.write_all(format!("{resp_line}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let raw = hub
            .call_raw(
                "rpc",
                serde_json::json!({
                    "id": "ssh-cu",
                    "method": "session.subscribe",
                    "params": {
                        "sessionId": "s1",
                        "sinceSeq": since_seq,
                        "tail": 200,
                        "expectedLastSeq": expected_last_seq
                    }
                }),
            )
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let sub_watermark = conn.subs.lock().unwrap().get("s1").copied();
        main_rpc.close();
        main_srv.abort();
        bulk_srv.abort();
        let m = main_calls.lock().unwrap().clone();
        let b = bulk_calls.lock().unwrap().clone();
        (parsed, m, b, sub_watermark)
    }

    // 1. Small delta (<= 8): stays on main channel as a single RPC, zero bulk calls.
    let (res_small, main_small, bulk_small, wm_small) =
        run_catchup(10, 14, 14, BulkMode::NewSince { bulk_max: 14, has_more: false }).await;
    assert_eq!(main_small.len(), 1);
    assert_eq!(main_small[0].1["sinceSeq"], 10);
    assert!(bulk_small.is_empty());
    let seqs_small: Vec<i64> = res_small["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_small, vec![11, 12, 13, 14]);
    assert_eq!(wm_small, Some(14));

    // 2. Large delta on new v2 daemon: 1-RTT concurrent bulk catch-up, zero-parse splice, `hasMore` omitted.
    let (res_new, main_new, bulk_new, wm_new) =
        run_catchup(10, 35, 35, BulkMode::NewSince { bulk_max: 35, has_more: false }).await;
    assert_eq!(main_new.len(), 1);
    assert_eq!(main_new[0].1["sinceSeq"], 0);
    assert_eq!(main_new[0].1["tail"], 0);
    assert_eq!(bulk_new.len(), 1);
    assert_eq!(bulk_new[0].1["sinceSeq"], 10);
    assert!(res_new.get("hasMore").is_none());
    let seqs_new: Vec<i64> = res_new["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_new, (11..=35).collect::<Vec<_>>());
    assert_eq!(wm_new, Some(35));

    // 3. Large delta on running session with small forward delta (bulk stopped at 33, anchor moved to 35).
    let (res_fwd, main_fwd, bulk_fwd, wm_fwd) =
        run_catchup(10, 35, 35, BulkMode::NewSince { bulk_max: 33, has_more: false }).await;
    assert_eq!(main_fwd.len(), 2);
    assert_eq!(main_fwd[1].1["sinceSeq"], 33);
    assert_eq!(bulk_fwd.len(), 1);
    let seqs_fwd: Vec<i64> = res_fwd["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_fwd, (11..=35).collect::<Vec<_>>());
    assert_eq!(wm_fwd, Some(35));

    // 4. Large delta against older v2 daemon (ignores `sinceSeq`, returns tail [5..=35]): strips <= 10 cleanly.
    let (res_old, main_old, bulk_old, wm_old) =
        run_catchup(10, 35, 35, BulkMode::OldTail { tail_start: 5, bulk_max: 35 }).await;
    assert_eq!(main_old.len(), 1);
    assert_eq!(bulk_old.len(), 1);
    assert!(res_old.get("hasMore").is_none());
    let seqs_old: Vec<i64> = res_old["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_old, (11..=35).collect::<Vec<_>>());
    assert_eq!(wm_old, Some(35));

    // 5. Truncated burst (`hasMore: true` on new daemon): falls back safely to main `session.subscribe(sinceSeq: 10)`.
    let (res_fb, main_fb, bulk_fb, wm_fb) =
        run_catchup(10, 35, 40, BulkMode::NewSince { bulk_max: 35, has_more: true }).await;
    assert_eq!(bulk_fb.len(), 1);
    assert_eq!(main_fb.len(), 2);
    assert_eq!(main_fb[1].1["sinceSeq"], 10);
    let seqs_fb: Vec<i64> = res_fb["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs_fb, (11..=40).collect::<Vec<_>>());
    assert_eq!(wm_fb, Some(40));
}

#[tokio::test]
async fn ssh_v2_fast_path_delta_failure_and_large_skew_skip_redundant_parse_and_rpc() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
    add_ssh_host(&hub, "ssh-fp", 22).await;
    let conn = hub.conn("ssh-fp");
    conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

    let (main_c, main_s) = tokio::io::duplex(32768);
    let (mr, mw) = tokio::io::split(main_c);
    let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

    let (bulk_c, bulk_s) = tokio::io::duplex(32768);
    let (br, bw) = tokio::io::split(bulk_c);
    let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
    *conn.bulk.lock().await = super::Bulk {
        conn_id: 1,
        cmd: None,
        local: false,
        rpc: Some(bulk_rpc),
        ..super::Bulk::default()
    };

    let main_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let bulk_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let mc = main_calls.clone();
    let bc = bulk_calls.clone();

    let main_srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(main_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            mc.lock().unwrap().push(req.params.clone());
            let resp = if req.params["sinceSeq"].as_i64().unwrap_or(0) > 0 {
                // Simulate transient delta RPC failure on the fast path.
                serde_json::json!({"id": req.id, "error": {"code": -32000, "message": "transient delta failure"}})
            } else {
                serde_json::json!({
                    "id": req.id,
                    "result": {
                        "info": {"id": "s1", "lastSeq": 7},
                        "events": [],
                        "hasMore": true,
                        "serverNow": 1000,
                        "maxSeq": 0
                    }
                })
            };
            sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        }
    });

    let bulk_srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(bulk_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            bc.lock().unwrap().push(req.params.clone());
            let resp_line = if req.params.get("beforeSeq").is_some() {
                format!(
                    "{{\"id\":{},\"result\":{{\"events\":[{{\"seq\":5,\"ts\":50,\"kind\":\"user_message\",\"text\":\"m5\"}},{{\"seq\":6,\"ts\":60,\"kind\":\"user_message\",\"text\":\"m6\"}},{{\"seq\":7,\"ts\":70,\"kind\":\"user_message\",\"text\":\"m7\"}}],\"hasMore\":false,\"maxSeq\":7}}}}",
                    req.id
                )
            } else {
                // Canonical fast-path shape with `maxSeq: 5 < anchor: 7`.
                format!(
                    "{{\"id\":{},\"result\":{{\"events\":[{{\"seq\":5,\"ts\":50,\"kind\":\"user_message\",\"text\":\"m5\"}}],\"hasMore\":false,\"maxSeq\":5}}}}",
                    req.id
                )
            };
            sw.write_all(format!("{resp_line}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        }
    });

    let raw = hub
        .call_raw(
            "rpc",
            serde_json::json!({"id": "ssh-fp", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}),
        )
        .await
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    main_rpc.close();
    main_srv.abort();
    bulk_srv.abort();

    let m = main_calls.lock().unwrap().clone();
    let b = bulk_calls.lock().unwrap().clone();
    // Main received initial `subscribe(tail: 0)` + exactly ONE delta `subscribe(sinceSeq: 5)` (no duplicate retry).
    assert_eq!(m.len(), 2, "must not duplicate delta subscribe on fast-path failure: {m:?}");
    assert_eq!(m[1]["sinceSeq"], 5);
    assert_eq!(b.len(), 2);
    assert_eq!(b[1]["beforeSeq"], 8);
    let seqs: Vec<i64> = parsed["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs, vec![5, 6, 7]);
}

#[tokio::test]
async fn legacy_remote_media_range_caches_full_file_and_fetches_once() {
    use base64::Engine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
    add_ssh_host(&hub, "ssh-legacy", 22).await;
    let conn = hub.conn("ssh-legacy");
    conn.protocol_version.store(2, Ordering::SeqCst);

    let (main_c, main_s) = tokio::io::duplex(65536);
    let (mr, mw) = tokio::io::split(main_c);
    let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
    *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });
    *conn.bulk.lock().await = super::Bulk {
        conn_id: 1,
        cmd: None,
        local: false,
        rpc: None,
        io_rpc: None,
        session_disabled: true,
        io_disabled: true,
    };

    // Construct a valid MP4 payload (128 KiB) with `ftypisom` magic bytes
    let mut mp4 = vec![0u8; 128 * 1024];
    mp4[..12].copy_from_slice(&[0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm']);
    for (i, b) in mp4[12..].iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&mp4);
    let rpc_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let rpc_calls_srv = rpc_calls.clone();
    let b64_srv = b64.clone();

    let main_srv = tokio::spawn(async move {
        let (sr, mut sw) = tokio::io::split(main_s);
        let mut lines = tokio::io::BufReader::new(sr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
            rpc_calls_srv.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.method, "fs.read");
            let resp = serde_json::json!({
                "id": req.id,
                "result": { "base64": b64_srv, "size": 128 * 1024 }
            });
            sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        }
    });

    let tok = hub.previews.file_token_ext(
        "ssh-legacy",
        "/remote/demo.mp4",
        None,
        50 * 1024 * 1024,
        crate::preview::PreviewFileKind::Video,
        false,
        false, // legacy daemon without range support
    );
    let path = format!("{tok}/demo.mp4");

    // 1. HEAD populates cache with 1 remote RPC
    let r_head = hub.serve_preview_range(&path, None, true).await.unwrap();
    assert_eq!(r_head.status, 200);
    assert_eq!(r_head.content_length, 128 * 1024);
    assert!(r_head.body.is_empty());
    assert_eq!(rpc_calls.load(Ordering::SeqCst), 1);

    // 2. Safari probe bytes=0-1 hits cache (0 extra RPCs) and returns exact 2 bytes
    let r_probe = hub.serve_preview_range(&path, Some("bytes=0-1"), false).await.unwrap();
    assert_eq!(r_probe.status, 206);
    assert_eq!(r_probe.content_range.as_deref(), Some("bytes 0-1/131072"));
    assert_eq!(r_probe.body, mp4[0..2]);

    // 3. Open-ended bytes=0- hits cache (0 extra RPCs)
    let r_open = hub.serve_preview_range(&path, Some("bytes=0-"), false).await.unwrap();
    assert_eq!(r_open.status, 206);
    assert_eq!(r_open.body.len(), 128 * 1024);

    // 4. Mid-file bounded seek & suffix tail probe hit cache (0 extra RPCs)
    let r_mid = hub.serve_preview_range(&path, Some("bytes=4096-4195"), false).await.unwrap();
    assert_eq!(r_mid.status, 206);
    assert_eq!(r_mid.body, mp4[4096..=4195]);

    let r_tail = hub.serve_preview_range(&path, Some("bytes=-64"), false).await.unwrap();
    assert_eq!(r_tail.status, 206);
    assert_eq!(r_tail.body, mp4[128 * 1024 - 64..]);

    assert_eq!(rpc_calls.load(Ordering::SeqCst), 1, "legacy remote media must only be fetched once across Range probes");
    main_rpc.close();
    main_srv.abort();
}

#[tokio::test]
async fn serve_preview_range_enforces_sandbox_csp_for_image_and_generic() {
    let (dir, hub, _events) = test_hub();
    hub.add_test_local_host();

    let svg_path = dir.path().join("diagram.svg");
    let html_path = dir.path().join("page.html");
    std::fs::write(
        &svg_path,
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
    )
    .unwrap();
    std::fs::write(&html_path, b"<!doctype html><script>alert(1)</script>").unwrap();

    let svg_tok = hub
        .call(
            "preview.file",
            serde_json::json!({
                "id": "local",
                "path": svg_path.display().to_string(),
                "kind": "image"
            }),
        )
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let svg_resp = hub
        .serve_preview_range(&format!("{svg_tok}/diagram.svg"), None, false)
        .await
        .unwrap();
    let svg_csp = svg_resp.csp.as_deref().expect("Image preview must carry CSP");
    assert!(svg_csp.contains("sandbox"), "svg_csp={svg_csp}");
    assert!(!svg_csp.contains("allow-scripts"), "svg_csp={svg_csp}");
    assert!(!svg_csp.contains("allow-same-origin"), "svg_csp={svg_csp}");
    assert!(svg_csp.contains("default-src 'none'"), "svg_csp={svg_csp}");

    let gen_tok = hub
        .call(
            "preview.file",
            serde_json::json!({
                "id": "local",
                "path": html_path.display().to_string(),
                "kind": ""
            }),
        )
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let gen_resp = hub
        .serve_preview_range(&format!("{gen_tok}/page.html"), None, false)
        .await
        .unwrap();
    let gen_csp = gen_resp.csp.as_deref().expect("Generic preview must carry CSP");
    assert!(gen_csp.contains("sandbox"), "gen_csp={gen_csp}");
    assert!(!gen_csp.contains("allow-scripts"), "gen_csp={gen_csp}");
    assert!(!gen_csp.contains("allow-same-origin"), "gen_csp={gen_csp}");
    assert!(gen_csp.contains("default-src 'none'"), "gen_csp={gen_csp}");
}

#[tokio::test]
async fn hosts_save_blocks_secret_transplantation_on_endpoint_change() {
    let (_dir, hub, _events) = test_hub();
    hub.call(
        "hosts.save",
        serde_json::json!({
            "host": {
                "id": "ssh-sec",
                "name": "Prod",
                "kind": "ssh",
                "autoConnect": false,
                "ssh": {
                    "host": "prod.example",
                    "port": 22,
                    "user": "alice",
                    "jumpHostId": "bastion-1",
                    "auth": "password",
                    "password": "s3cr3t-password",
                    "passphrase": "s3cr3t-passphrase",
                    "keyText": "-----BEGIN KEY-----"
                }
            }
        }),
    )
    .await
    .unwrap();

    // Renaming while keeping (kind, host, port, user, jumpHostId) unchanged preserves redacted secrets
    hub.call(
        "hosts.save",
        serde_json::json!({
            "host": {
                "id": "ssh-sec",
                "name": "Prod Renamed",
                "kind": "ssh",
                "autoConnect": false,
                "ssh": {
                    "host": "prod.example",
                    "port": 22,
                    "user": "alice",
                    "jumpHostId": "bastion-1",
                    "auth": "password",
                    "password": "********",
                    "passphrase": "********",
                    "keyText": "********"
                }
            }
        }),
    )
    .await
    .unwrap();
    let saved = hub.host("ssh-sec").unwrap();
    let ssh = saved.ssh.as_ref().unwrap();
    assert_eq!(ssh.password, "s3cr3t-password");
    assert_eq!(ssh.passphrase, "s3cr3t-passphrase");
    assert_eq!(ssh.key_text, "-----BEGIN KEY-----");

    // Mutating host, port, user, or jumpHostId while keeping any masked secret must fail with INVALID_PARAMS
    for (mut_host, mut_port, mut_user, mut_jump, pwd, pass, key) in [
        ("evil.example", 22u16, "alice", "bastion-1", "********", "", ""),
        ("prod.example", 2222u16, "alice", "bastion-1", "", "********", ""),
        ("prod.example", 22u16, "mallory", "bastion-1", "", "", "********"),
        ("prod.example", 22u16, "alice", "bastion-evil", "********", "", ""),
    ] {
        let err = hub
            .call(
                "hosts.save",
                serde_json::json!({
                    "host": {
                        "id": "ssh-sec",
                        "name": "Prod Renamed",
                        "kind": "ssh",
                        "autoConnect": false,
                        "ssh": {
                            "host": mut_host,
                            "port": mut_port,
                            "user": mut_user,
                            "jumpHostId": mut_jump,
                            "auth": "password",
                            "password": pwd,
                            "passphrase": pass,
                            "keyText": key
                        }
                    }
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(super::error_code(&err), Some(yi_proto::error_codes::INVALID_PARAMS));
    }

    // Stored secrets and endpoint must remain intact after rejected attempts
    let after = hub.host("ssh-sec").unwrap();
    let ssh_after = after.ssh.as_ref().unwrap();
    assert_eq!(ssh_after.host, "prod.example");
    assert_eq!(ssh_after.port, 22);
    assert_eq!(ssh_after.user, "alice");
    assert_eq!(ssh_after.jump_host_id, "bastion-1");
    assert_eq!(ssh_after.password, "s3cr3t-password");
    assert_eq!(ssh_after.passphrase, "s3cr3t-passphrase");
    assert_eq!(ssh_after.key_text, "-----BEGIN KEY-----");

    // Providing a new explicit password when changing endpoint succeeds cleanly
    hub.call(
        "hosts.save",
        serde_json::json!({
            "host": {
                "id": "ssh-sec",
                "name": "Staging",
                "kind": "ssh",
                "autoConnect": false,
                "ssh": {
                    "host": "staging.example",
                    "port": 2222,
                    "user": "bob",
                    "auth": "password",
                    "password": "new-password",
                    "passphrase": "",
                    "keyText": ""
                }
            }
        }),
    )
    .await
    .unwrap();
    let updated = hub.host("ssh-sec").unwrap();
    assert_eq!(updated.ssh.as_ref().unwrap().password, "new-password");
}
