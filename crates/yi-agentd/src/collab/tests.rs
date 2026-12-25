use super::types::*;
use super::*;
use crate::capabilities::policy::{
    action_allowed, allows_parent_context_injection, check_external_session_access,
    resolve_external_caller, worker_can_read_session,
};
use crate::capabilities::{CallerContext, CancelToken, ExternalConnectHint};
use crate::console_mcp::CONSOLE_SPEC;
use crate::hub::{CreateParams, Hub};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use yi_proto::{CollabReadScope, SessionStatus, ToolKind};

fn test_hub_enabled() -> Arc<Hub> {
    let mut settings = yi_proto::DaemonSettings::default();
    settings.console_mcp.external.enabled = true;
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
    crate::hub::test_hold_launches(&hub);
    hub
}

fn init_git_repo(repo: &Path) {
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.com"]);
    std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[tokio::test]
async fn spawn_idempotency_and_external_coordinator_hub() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let hub = test_hub_enabled();

    let hint_cursor = ExternalConnectHint {
        principal_slug: Some("cursor".into()),
        client_name: Some("Cursor".into()),
        connection_id: "c-cursor".into(),
        cwd: Some(cwd.clone()),
        ..Default::default()
    };
    let hint_other = ExternalConnectHint {
        principal_slug: Some("claude-desktop".into()),
        client_name: Some("Claude Desktop".into()),
        connection_id: "c-other".into(),
        cwd: Some(cwd.clone()),
        ..Default::default()
    };

    let req = json!({
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "yi_call",
            "arguments": {
                "action": "collab.spawn",
                "args": {
                    "agent": "claude",
                    "title": "Research auth",
                    "prompt": "Inspect auth flow.",
                    "idempotencyKey": "spawn-auth-1"
                }
            }
        }
    });
    let r1 = hub
        .console_mcp
        .external_call(&hub, hint_cursor.clone(), req.clone())
        .await
        .unwrap();
    assert_eq!(r1["isError"], false, "{r1:?}");
    let r2 = hub
        .console_mcp
        .external_call(&hub, hint_cursor.clone(), req)
        .await
        .unwrap();
    assert_eq!(r2["isError"], false, "{r2:?}");
    assert_eq!(r1["structuredContent"]["runId"], r2["structuredContent"]["runId"]);
    assert_eq!(r1["structuredContent"]["taskId"], r2["structuredContent"]["taskId"]);
    assert_eq!(r1["structuredContent"]["sessionId"], r2["structuredContent"]["sessionId"]);

    let run_id = r1["structuredContent"]["runId"].as_str().unwrap().to_string();
    let hub_sid = r1["structuredContent"]["hubSessionId"].as_str().unwrap().to_string();
    let hub_info = hub.info(&hub_sid).unwrap();
    assert_eq!(hub_info.tool, ToolKind::Files);
    assert_eq!(hub_info.title, "MCP · Cursor");

    let r3 = hub
        .console_mcp
        .external_call(
            &hub,
            hint_cursor.clone(),
            json!({
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": {
                        "action": "collab.spawn",
                        "args": {
                            "runId": run_id,
                            "agent": "claude",
                            "title": "Research db",
                            "prompt": "Inspect db schema."
                        }
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(r3["isError"], false, "{r3:?}");
    assert_eq!(r3["structuredContent"]["hubSessionId"], hub_sid);

    let denied = hub
        .console_mcp
        .external_call(
            &hub,
            hint_other,
            json!({
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": { "action": "collab.status", "args": { "runId": run_id } }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(denied["isError"], true);
}

#[tokio::test]
async fn authoritative_state_machine_finishing_unknown_error_and_retry_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let hub = test_hub_enabled();
    let settings = hub.settings.read().unwrap().clone();
    let ext = resolve_external_caller(
        &hub,
        &settings,
        &ExternalConnectHint {
            principal_slug: Some("cursor".into()),
            connection_id: "c-sm".into(),
            cwd: Some(cwd.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let caller = CallerContext::External(Box::new(ext));

    let spawn_one = |run_id: Option<String>, title: &str| {
        hub.collab
            .spawn_worker(
                &hub,
                &caller,
                SpawnWorkerInput {
                    run_id,
                    run_title: Some("SM Test".into()),
                    title: Some(title.into()),
                    prompt: format!("Work on {title}"),
                    agent: Some("claude".into()),
                    model: None,
                    effort: None,
                    permission_mode: None,
                    read_only: false,
                    read_scope: CollabReadScope::None,
                    workspace_mode: CollabWorkspaceMode::Shared,
                    workspace_source: CollabWorkspaceSource::Head,
                    base_branch: None,
                    branch: None,
                    cwd: Some(cwd.clone()),
                    notify_parent: false,
                },
            )
            .unwrap()
    };

    // Case A: report(done) while Running -> Finishing -> normal TurnEnd -> Completed(Success)
    let a = spawn_one(None, "Task A");
    let run_id = a["runId"].as_str().unwrap().to_string();
    let task_a = a["taskId"].as_str().unwrap().to_string();
    let sid_a = a["sessionId"].as_str().unwrap().to_string();
    let mut sess_a = hub.info(&sid_a).unwrap();
    sess_a.status = SessionStatus::Running;
    let meta_a = sess_a.collab.clone().unwrap();
    let rep = hub
        .collab
        .record_report(&hub, &sess_a, &meta_a, "done", "Finished A", vec!["a.rs".into()])
        .unwrap();
    assert_eq!(rep["status"], "finishing");
    assert_eq!(
        hub.store.get_collab_task(&task_a).unwrap().unwrap().status,
        CollabTaskStatus::Finishing
    );
    hub.collab.on_turn_settled(&hub, &sid_a, Some("end_turn"), false, true);
    assert_eq!(
        hub.store.get_collab_task(&task_a).unwrap().unwrap().status,
        CollabTaskStatus::Finishing
    );
    hub.collab.on_turn_settled(&hub, &sid_a, Some("end_turn"), false, false);
    let ta = hub.store.get_collab_task(&task_a).unwrap().unwrap();
    assert_eq!(ta.status, CollabTaskStatus::Completed);
    assert_eq!(ta.outcome, CollabOutcome::Success);

    // Case B: report(done) -> Finishing -> TurnEnd(error) -> Failed (never false success!)
    let b = spawn_one(Some(run_id.clone()), "Task B");
    let task_b = b["taskId"].as_str().unwrap().to_string();
    let sid_b = b["sessionId"].as_str().unwrap().to_string();
    let mut sess_b = hub.info(&sid_b).unwrap();
    sess_b.status = SessionStatus::Running;
    let meta_b = sess_b.collab.clone().unwrap();
    hub.collab
        .record_report(&hub, &sess_b, &meta_b, "done", "Almost done", vec![])
        .unwrap();
    assert_eq!(
        hub.store.get_collab_task(&task_b).unwrap().unwrap().status,
        CollabTaskStatus::Finishing
    );
    hub.collab.on_turn_settled(&hub, &sid_b, Some("error"), false, false);
    let tb = hub.store.get_collab_task(&task_b).unwrap().unwrap();
    assert_eq!(tb.status, CollabTaskStatus::Failed);
    assert_eq!(tb.outcome, CollabOutcome::Failed);

    // Case C: Natural TurnEnd without report(done) -> Completed(Unknown)
    let c = spawn_one(Some(run_id.clone()), "Task C");
    let task_c = c["taskId"].as_str().unwrap().to_string();
    let sid_c = c["sessionId"].as_str().unwrap().to_string();
    hub.collab.on_turn_settled(&hub, &sid_c, Some("end_turn"), false, false);
    let tc = hub.store.get_collab_task(&task_c).unwrap().unwrap();
    assert_eq!(tc.status, CollabTaskStatus::Completed);
    assert_eq!(tc.outcome, CollabOutcome::Unknown);

    // Case D: Generational retry isolation — late Attempt #1 signals cannot corrupt Attempt #2
    let retry = hub
        .collab
        .retry_task(
            &hub,
            &caller,
            RetryTaskInput {
                task_id: task_b.clone(),
                prompt: Some("Retry B cleanly".into()),
                agent: None,
                model: None,
                effort: None,
            },
        )
        .unwrap();
    assert_eq!(retry["attemptNo"], 2);
    let retry_sid = retry["sessionId"].as_str().unwrap().to_string();
    assert!(
        hub.info(&retry_sid).unwrap().ai_dispatched,
        "collab.retry worker must set ai_dispatched = true"
    );
    assert!(!hub.info(&retry_sid).unwrap().user_taken_over);
    let att2_id = retry["attemptId"].as_str().unwrap().to_string();
    let late_rep = hub
        .collab
        .record_report(&hub, &sess_b, &meta_b, "done", "Stale attempt 1 done", vec![])
        .unwrap();
    assert_eq!(late_rep["superseded"], true);
    let late_ask = hub
        .collab
        .record_question(&hub, &meta_b, "Stale attempt 1 question?", vec![])
        .unwrap();
    assert_eq!(late_ask["superseded"], true);
    hub.collab.on_turn_settled(&hub, &sid_b, Some("error"), false, false);

    let tb_after = hub.store.get_collab_task(&task_b).unwrap().unwrap();
    assert_eq!(tb_after.latest_attempt_id.as_deref(), Some(att2_id.as_str()));
    assert_eq!(tb_after.status, CollabTaskStatus::Running);
    assert_eq!(tb_after.outcome, CollabOutcome::Pending);
}

#[tokio::test]
async fn readonly_worker_collab_signals_and_same_run_read_scope_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let hub = test_hub_enabled();
    let settings = hub.settings.read().unwrap().clone();

    let parent = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            ..Default::default()
        })
        .unwrap();
    let unrelated_side = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            parent_id: Some(parent.id.clone()),
            side_chat: true,
            ..Default::default()
        })
        .unwrap();
    let parent_caller = CallerContext::from_session(
        parent.clone(),
        PathBuf::from(&parent.cwd),
        false,
        "c-main".into(),
    );

    let spawn_ro = |run_id: Option<String>, scope: CollabReadScope, title: &str| {
        let v = hub
            .collab
            .spawn_worker(
                &hub,
                &parent_caller,
                SpawnWorkerInput {
                    run_id,
                    run_title: None,
                    title: Some(title.into()),
                    prompt: "Research codebase".into(),
                    agent: Some("claude".into()),
                    model: None,
                    effort: None,
                    permission_mode: None,
                    read_only: true,
                    read_scope: scope,
                    workspace_mode: CollabWorkspaceMode::Shared,
                    workspace_source: CollabWorkspaceSource::Head,
                    base_branch: None,
                    branch: None,
                    cwd: Some(cwd.clone()),
                    notify_parent: false,
                },
            )
            .unwrap();
        (
            v["runId"].as_str().unwrap().to_string(),
            hub.info(v["sessionId"].as_str().unwrap()).unwrap(),
        )
    };

    // Run 1: 4 workers sharing the same run_id
    let (run1, w_none) = spawn_ro(None, CollabReadScope::None, "Worker None");
    let (_, w_parent) = spawn_ro(Some(run1.clone()), CollabReadScope::Parent, "Worker Parent");
    let (_, w_siblings) = spawn_ro(Some(run1.clone()), CollabReadScope::Siblings, "Worker Siblings");
    let (_, w_family) = spawn_ro(Some(run1), CollabReadScope::Family, "Worker Family");
    // Run 2: separate Run under the SAME parent session
    let (_run2, w_other_run) = spawn_ro(None, CollabReadScope::Siblings, "Worker Other Run");

    assert_eq!(w_none.permission_mode.as_deref(), Some("plan"));

    // 1. Read-only (`plan`) Worker can call `collab.report` & `collab.ask` via CollabSignal
    let worker_ctx = CallerContext::from_session(
        w_none.clone(),
        PathBuf::from(&w_none.cwd),
        true,
        "c-w".into(),
    );
    let report_act = CONSOLE_SPEC.find_action(Some("collab"), "report").unwrap().1;
    let ask_act = CONSOLE_SPEC.find_action(Some("collab"), "ask").unwrap().1;
    let spawn_act = CONSOLE_SPEC.find_action(Some("collab"), "spawn").unwrap().1;
    let mem_save = CONSOLE_SPEC.find_action(Some("memory"), "save").unwrap().1;
    let wt_add = CONSOLE_SPEC.find_action(Some("worktree"), "add").unwrap().1;
    assert!(action_allowed(&hub, &worker_ctx, &settings, "collab", report_act).is_ok());
    assert!(action_allowed(&hub, &worker_ctx, &settings, "collab", ask_act).is_ok());
    assert!(action_allowed(&hub, &worker_ctx, &settings, "collab", spawn_act).is_err());
    assert!(action_allowed(&hub, &worker_ctx, &settings, "memory", mem_save).is_err());
    assert!(action_allowed(&hub, &worker_ctx, &settings, "worktree", wt_add).is_err());

    // 2. `readScope: none` hides parent, siblings, other runs, and normal side chats
    assert_eq!(worker_can_read_session(&w_none, &parent), Some(false));
    assert_eq!(worker_can_read_session(&w_none, &w_parent), Some(false));
    assert_eq!(worker_can_read_session(&w_none, &w_none), Some(true));
    assert!(!crate::session_mcp::can_read(&hub, &w_none, &parent));
    assert!(!allows_parent_context_injection(&w_none));
    assert!(hub.can_native_fork_side(&w_none).is_none());

    let related_none = crate::session_mcp::call_list_related(&hub, &w_none.id);
    let rel_ids: Vec<&str> = related_none["structuredContent"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["sessionId"].as_str())
        .collect();
    assert_eq!(rel_ids, vec![w_none.id.as_str()]);

    // 3. `readScope: parent` sees ONLY parent
    assert_eq!(worker_can_read_session(&w_parent, &parent), Some(true));
    assert_eq!(worker_can_read_session(&w_parent, &w_none), Some(false));
    assert!(allows_parent_context_injection(&w_parent));

    // 4. `readScope: siblings` sees ONLY same-Run Workers — NEVER other Runs or unrelated side chats!
    assert_eq!(worker_can_read_session(&w_siblings, &parent), Some(false));
    assert_eq!(worker_can_read_session(&w_siblings, &w_none), Some(true));
    assert_eq!(worker_can_read_session(&w_siblings, &w_other_run), Some(false));
    assert_eq!(worker_can_read_session(&w_siblings, &unrelated_side), Some(false));
    assert!(!allows_parent_context_injection(&w_siblings));

    // 5. `readScope: family` sees parent + same-Run siblings, NEVER other Runs or unrelated side chats
    assert_eq!(worker_can_read_session(&w_family, &parent), Some(true));
    assert_eq!(worker_can_read_session(&w_family, &w_none), Some(true));
    assert_eq!(worker_can_read_session(&w_family, &w_other_run), Some(false));
    assert_eq!(worker_can_read_session(&w_family, &unrelated_side), Some(false));
    assert!(allows_parent_context_injection(&w_family));

    // 6. `CreateParams.collab` is `#[serde(skip)]` and cannot be forged via RPC JSON
    let forged: CreateParams = serde_json::from_value(json!({
        "tool": "claude",
        "cwd": cwd,
        "sideChat": true,
        "worktree": true,
        "collab": {
            "runId": "run-forged",
            "taskId": "task-forged",
            "attemptId": "att-forged",
            "attemptNo": 1,
            "coordinatorPrincipalId": "ext:evil"
        }
    }))
    .unwrap();
    assert!(forged.collab.is_none());
}

#[tokio::test]
async fn event_driven_wait_ask_reply_cancel_stalled_all_and_stop_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let hub = test_hub_enabled();
    let settings = hub.settings.read().unwrap().clone();
    let ext = resolve_external_caller(
        &hub,
        &settings,
        &ExternalConnectHint {
            principal_slug: Some("cursor".into()),
            connection_id: "c-wait".into(),
            cwd: Some(cwd.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let caller = CallerContext::External(Box::new(ext));

    let spawned = hub
        .collab
        .spawn_worker(
            &hub,
            &caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: None,
                title: Some("Ask Flow".into()),
                prompt: "Implement feature".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Shared,
                workspace_source: CollabWorkspaceSource::Head,
                base_branch: None,
                branch: None,
                cwd: Some(cwd.clone()),
                notify_parent: false,
            },
        )
        .unwrap();
    let run_id = spawned["runId"].as_str().unwrap().to_string();
    let task_id = spawned["taskId"].as_str().unwrap().to_string();
    let sid = spawned["sessionId"].as_str().unwrap().to_string();
    let cursor0 = spawned["cursor"].as_u64().unwrap();
    // Hold the Worker at Running with an in-memory adapter instead of depending on a real CLI process
    let _worker_rx = crate::hub::test_attach_mock_adapter(&hub, &sid, SessionStatus::Running);
    let meta = hub.info(&sid).unwrap().collab.unwrap();

    // 1. Concurrent `wait` wakes immediately when Worker calls `collab.ask`
    let h_wait = hub.clone();
    let c_wait = caller.clone();
    let r_wait = run_id.clone();
    let wait_task = tokio::spawn(async move {
        let cancel = CancelToken::new();
        h_wait
            .collab
            .wait_for_events(
                &h_wait,
                &c_wait,
                WaitInput {
                    run_id: Some(r_wait),
                    task_ids: vec![],
                    cursor: cursor0,
                    wait_for: "any".into(),
                    timeout_ms: 5_000,
                },
                &cancel,
            )
            .await
            .unwrap()
    });

    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    let asked = hub
        .collab
        .record_question(&hub, &meta, "Keep v1 compat?", vec!["Yes".into(), "No".into()])
        .unwrap();
    let qid = asked["questionId"].as_str().unwrap().to_string();

    hub.collab.on_turn_settled(&hub, &sid, Some("end_turn"), false, false);
    assert_eq!(
        hub.store.get_collab_task(&task_id).unwrap().unwrap().status,
        CollabTaskStatus::WaitingReply
    );

    let waited = tokio::time::timeout(std::time::Duration::from_secs(2), wait_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(waited["timedOut"], false);
    assert_eq!(waited["cancelled"], false);
    assert_eq!(waited["pendingQuestions"][0]["id"], qid);
    let cursor1 = waited["nextCursor"].as_u64().unwrap();

    // 2. Coordinator replies -> task returns to Running
    let replied = hub
        .collab
        .reply_to_question(&hub, &caller, Some(&qid), None, "Yes, keep compat")
        .unwrap();
    assert_eq!(replied["status"], "running");
    assert_eq!(
        hub.store.get_collab_task(&task_id).unwrap().unwrap().status,
        CollabTaskStatus::Running
    );
    let cursor2 = replied["cursor"].as_u64().unwrap().max(cursor1);

    // 3. Cancelling `wait` releases ONLY the wait and NEVER stops the Worker
    let cancel_tok = CancelToken::new();
    let cancel_clone = cancel_tok.clone();
    let h_cancel = hub.clone();
    let c_cancel = caller.clone();
    let r_cancel = run_id.clone();
    let wait_cancel = tokio::spawn(async move {
        h_cancel
            .collab
            .wait_for_events(
                &h_cancel,
                &c_cancel,
                WaitInput {
                    run_id: Some(r_cancel),
                    task_ids: vec![],
                    cursor: cursor2,
                    wait_for: "all".into(),
                    timeout_ms: 10_000,
                },
                &cancel_clone,
            )
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    cancel_tok.cancel();
    let cancelled_res = tokio::time::timeout(std::time::Duration::from_secs(2), wait_cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled_res["cancelled"], true);
    assert_eq!(
        hub.store.get_collab_task(&task_id).unwrap().unwrap().status,
        CollabTaskStatus::Running
    );

    // 4. `waitFor="all"` with `cursor > 0` wakes immediately when Task B finishes while Task A is
    //    `WaitingReply` (no tasks remain in progress), and `collab.send` clears ghost pending questions!
    let task_b = hub
        .collab
        .spawn_worker(
            &hub,
            &caller,
            SpawnWorkerInput {
                run_id: Some(run_id.clone()),
                run_title: None,
                title: Some("Task B".into()),
                prompt: "Finish fast".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Shared,
                workspace_source: CollabWorkspaceSource::Head,
                base_branch: None,
                branch: None,
                cwd: Some(cwd.clone()),
                notify_parent: false,
            },
        )
        .unwrap();
    let sid_b = task_b["sessionId"].as_str().unwrap().to_string();
    let _ = hub.collab.record_question(&hub, &meta, "Another question?", vec![]).unwrap();
    let cursor3 = hub.collab.current_cursor();
    let h_all = hub.clone();
    let c_all = caller.clone();
    let r_all = run_id.clone();
    let wait_all = tokio::spawn(async move {
        let tok = CancelToken::new();
        h_all
            .collab
            .wait_for_events(
                &h_all,
                &c_all,
                WaitInput {
                    run_id: Some(r_all),
                    task_ids: vec![],
                    cursor: cursor3,
                    wait_for: "all".into(),
                    timeout_ms: 10_000,
                },
                &tok,
            )
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    hub.collab.on_turn_settled(&hub, &sid_b, Some("end_turn"), false, false);
    let woken = tokio::time::timeout(std::time::Duration::from_secs(2), wait_all)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(woken["timedOut"], false);
    assert_eq!(woken["allTerminal"], false);
    assert_eq!(woken["pendingQuestions"].as_array().unwrap().len(), 1);

    // Waking Task A via `collab.send` cancels the ghost pending question
    hub.collab
        .send_to_task(&hub, &caller, &task_id, "Proceed with option A")
        .unwrap();
    assert!(hub.store.list_collab_questions_for_run(&run_id, true).unwrap().is_empty());

    // 5. Stopping emits exactly ONE Cancelled event (no duplicate from `hub.interrupt`)
    let mut rx = hub.collab.events_tx.subscribe();
    let stop_res = hub.collab.stop(&hub, &caller, None, Some(&task_id)).unwrap();
    assert_eq!(stop_res["stoppedTaskIds"], json!([task_id]));
    assert!(!hub.collab.tracks_session(&sid));
    let ev1 = rx.try_recv().unwrap();
    assert_eq!(ev1.status, CollabTaskStatus::Cancelled);
    assert!(rx.try_recv().is_err(), "expected exactly one Cancelled event");
}

#[tokio::test]
async fn worktree_snapshot_retry_preserves_perm_and_allowed_roots_and_safe_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let wt_root = dir.path().join("worktrees");
    let non_git = dir.path().join("not-a-repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt_root).unwrap();
    std::fs::create_dir_all(&non_git).unwrap();
    init_git_repo(&repo);

    // Dirty parent working tree: staged + unstaged + untracked
    std::fs::write(repo.join("staged.txt"), "staged\n").unwrap();
    git_stdout(&repo, &["add", "staged.txt"]);
    std::fs::write(repo.join("base.txt"), "v1-dirty\n").unwrap();
    std::fs::write(repo.join("untracked.txt"), "untracked\n").unwrap();
    let parent_head = git_stdout(&repo, &["rev-parse", "HEAD"]);

    let mut settings = yi_proto::DaemonSettings::default();
    settings.console_mcp.external.enabled = true;
    settings.worktree_root = Some(wt_root.to_string_lossy().into_owned());
    settings.console_mcp.external.allowed_roots = vec![
        repo.to_string_lossy().into_owned(),
        non_git.to_string_lossy().into_owned(),
    ];
    settings.console_mcp.external.principals = vec![yi_proto::ExternalMcpPrincipal {
        id: "cursor".into(),
        name: "Cursor".into(),
        enabled: true,
        max_tier: yi_proto::ExternalMcpTier::Developer,
        ..Default::default()
    }];
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings.clone());
    crate::hub::test_hold_launches(&hub);
    let ext = resolve_external_caller(
        &hub,
        &settings,
        &ExternalConnectHint {
            principal_slug: Some("cursor".into()),
            client_name: Some("Cursor".into()),
            connection_id: "c-wt".into(),
            cwd: Some(repo.to_string_lossy().into_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let caller = CallerContext::External(Box::new(ext.clone()));

    // Snapshot failure on non-git dir must NOT leave an empty Run behind
    let runs_before = hub.store.list_collab_runs(None, true, 50).unwrap().len();
    assert!(hub
        .collab
        .spawn_worker(
            &hub,
            &caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: Some("Should Not Persist".into()),
                title: Some("Bad Snapshot".into()),
                prompt: "Fail cleanly".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Worktree,
                workspace_source: CollabWorkspaceSource::WorkingTree,
                base_branch: None,
                branch: None,
                cwd: Some(non_git.to_string_lossy().into_owned()),
                notify_parent: false,
            },
        )
        .is_err());
    assert_eq!(hub.store.list_collab_runs(None, true, 50).unwrap().len(), runs_before);

    // Spawn with explicit down-scoped `permissionMode: "default"` (below Developer ceiling `acceptEdits`)
    let spawned = hub
        .collab
        .spawn_worker(
            &hub,
            &caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: Some("Snapshot Run".into()),
                title: Some("Dirty WT Worker".into()),
                prompt: "Edit worker.txt".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: Some("default".into()),
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Worktree,
                workspace_source: CollabWorkspaceSource::WorkingTree,
                base_branch: None,
                branch: None,
                cwd: Some(repo.to_string_lossy().into_owned()),
                notify_parent: false,
            },
        )
        .unwrap();
    let run_id = spawned["runId"].as_str().unwrap().to_string();
    let task_id = spawned["taskId"].as_str().unwrap().to_string();
    let hub_sid = spawned["hubSessionId"].as_str().unwrap().to_string();
    let wt_path = PathBuf::from(spawned["worktreePath"].as_str().unwrap());
    let snap_commit = spawned["snapshotCommit"].as_str().unwrap().to_string();

    // 1. Snapshot commit has real parent == parent_head and carries dirty parent edits
    assert_eq!(git_stdout(&wt_path, &["rev-parse", &format!("{snap_commit}^")]), parent_head);
    let read_lf = |p: PathBuf| std::fs::read_to_string(p).unwrap().replace("\r\n", "\n");
    assert_eq!(read_lf(wt_path.join("base.txt")), "v1-dirty\n");
    assert_eq!(read_lf(wt_path.join("staged.txt")), "staged\n");
    assert_eq!(read_lf(wt_path.join("untracked.txt")), "untracked\n");

    // 2. Retry reusing worktree MUST preserve `permissionMode: "default"` AND populate
    //    `SessionInfo.worktree.repo_root` so `allowedRoots = [repo]` still authorizes Attempt #2!
    hub.collab.stop(&hub, &caller, None, Some(&task_id)).unwrap();
    let retried = hub
        .collab
        .retry_task(
            &hub,
            &caller,
            RetryTaskInput {
                task_id: task_id.clone(),
                prompt: Some("Retry edit worker.txt".into()),
                agent: None,
                model: None,
                effort: None,
            },
        )
        .unwrap();
    let sid2 = retried["sessionId"].as_str().unwrap().to_string();
    let info2 = hub.info(&sid2).unwrap();
    assert_eq!(info2.permission_mode.as_deref(), Some("default"));
    assert!(info2.worktree.is_some(), "reused worktree must populate SessionInfo.worktree");
    assert!(
        check_external_session_access(&hub, &ext, &info2, false).is_ok(),
        "Attempt #2 in reused worktree must pass allowedRoots via repo_root"
    );

    // 3. Worker edit delta vs `snapshotCommit` contains ONLY Worker's file
    std::fs::write(wt_path.join("worker.txt"), "from-worker\n").unwrap();
    git_stdout(&wt_path, &["add", "worker.txt"]);
    let delta_names = git_stdout(&wt_path, &["diff", "--cached", "--name-only", &snap_commit]);
    assert_eq!(delta_names, "worker.txt");

    // 4. Deleting Coordinator Hub preserves dirty Worker worktree on disk
    hub.delete(&hub_sid).unwrap();
    assert!(wt_path.is_dir());
    assert_eq!(read_lf(wt_path.join("worker.txt")), "from-worker\n");
    assert_eq!(
        hub.store.get_collab_task(&task_id).unwrap().unwrap().status,
        CollabTaskStatus::Cancelled
    );

    // 5. `collab.cleanup` refuses dirty worktree; succeeds after cleaning
    assert!(hub.collab.cleanup_worktree(&hub, &caller, &task_id, false).is_err());
    git_stdout(&wt_path, &["reset", "--hard", "HEAD"]);
    let _ = std::fs::remove_file(wt_path.join("worker.txt"));
    let cleaned = hub.collab.cleanup_worktree(&hub, &caller, &task_id, false).unwrap();
    assert_eq!(cleaned["removed"], true);
    assert!(!wt_path.exists());

    // 6. Archive finished Run
    let archived = hub.collab.archive_run(&hub, &caller, &run_id).unwrap();
    assert_eq!(archived["status"], "archived");
}

#[tokio::test]
async fn daemon_restart_reconciles_persisted_collab_runs_and_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("yi-agentd.db");
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();

    let (run_id, task_id) = {
        let mut settings = yi_proto::DaemonSettings::default();
        settings.console_mcp.external.enabled = true;
        let store = crate::store::Store::open(&db_path).unwrap();
        let hub = Hub::new(store, settings.clone());
        crate::hub::test_hold_launches(&hub);
        let ext = resolve_external_caller(
            &hub,
            &settings,
            &ExternalConnectHint {
                principal_slug: Some("cursor".into()),
                connection_id: "c-boot".into(),
                cwd: Some(cwd.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let caller = CallerContext::External(Box::new(ext));
        let sp = hub
            .collab
            .spawn_worker(
                &hub,
                &caller,
                SpawnWorkerInput {
                    run_id: None,
                    run_title: Some("Persist Run".into()),
                    title: Some("Survive Reboot".into()),
                    prompt: "Long task".into(),
                    agent: Some("claude".into()),
                    model: None,
                    effort: None,
                    permission_mode: None,
                    read_only: false,
                    read_scope: CollabReadScope::None,
                    workspace_mode: CollabWorkspaceMode::Shared,
                    workspace_source: CollabWorkspaceSource::Head,
                    base_branch: None,
                    branch: None,
                    cwd: Some(cwd.to_string_lossy().into_owned()),
                    notify_parent: false,
                },
            )
            .unwrap();
        (
            sp["runId"].as_str().unwrap().to_string(),
            sp["taskId"].as_str().unwrap().to_string(),
        )
    };

    let mut settings = yi_proto::DaemonSettings::default();
    settings.console_mcp.external.enabled = true;
    let store = crate::store::Store::open(&db_path).unwrap();
    let hub = Hub::new(store, settings);
    crate::hub::test_hold_launches(&hub);

    let task = hub.store.get_collab_task(&task_id).unwrap().unwrap();
    assert_eq!(task.status, CollabTaskStatus::Failed);
    assert_eq!(task.outcome, CollabOutcome::Failed);
    let run = hub.store.get_collab_run(&run_id).unwrap().unwrap();
    assert_eq!(run.status, CollabRunStatus::Failed);
}

#[tokio::test]
async fn collab_diff_and_three_way_apply_preserves_staged_unstaged_and_rolls_back_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let wt_root = dir.path().join("worktrees");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt_root).unwrap();
    init_git_repo(&repo);

    // Seed multi-line shared.txt + staged.txt
    std::fs::write(
        repo.join("shared.txt"),
        "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\n",
    )
    .unwrap();
    std::fs::write(repo.join("staged.txt"), "orig\n").unwrap();
    git_stdout(&repo, &["add", "."]);
    git_stdout(&repo, &["commit", "-m", "add shared and staged"]);

    // Parent has BOTH staged AND unstaged edits in `staged.txt`, plus an unstaged edit at top of `shared.txt`
    std::fs::write(repo.join("staged.txt"), "staged-line\n").unwrap();
    git_stdout(&repo, &["add", "staged.txt"]);
    std::fs::write(repo.join("staged.txt"), "staged-line\nunstaged-extra\n").unwrap();
    std::fs::write(
        repo.join("shared.txt"),
        "L1-parent-initial\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\n",
    )
    .unwrap();
    let staged_diff_before = git_stdout(&repo, &["diff", "--cached"]);

    let mut settings = yi_proto::DaemonSettings::default();
    settings.console_mcp.external.enabled = true;
    settings.console_mcp.autonomous_domains = vec!["collab".into()];
    settings.worktree_root = Some(wt_root.to_string_lossy().into_owned());
    settings.console_mcp.external.principals = vec![yi_proto::ExternalMcpPrincipal {
        id: "cursor".into(),
        name: "Cursor".into(),
        enabled: true,
        max_tier: yi_proto::ExternalMcpTier::Developer,
        ..Default::default()
    }];
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings.clone());
    crate::hub::test_hold_launches(&hub);
    let hint = ExternalConnectHint {
        principal_slug: Some("cursor".into()),
        client_name: Some("Cursor".into()),
        connection_id: "c-apply".into(),
        cwd: Some(repo.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let ext = resolve_external_caller(&hub, &settings, &hint).unwrap();
    let caller = CallerContext::External(Box::new(ext));

    // Spawn Worker #1 from dirty working_tree
    let sp1 = hub
        .collab
        .spawn_worker(
            &hub,
            &caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: Some("Apply Run".into()),
                title: Some("Worker 1".into()),
                prompt: "Edit bottom of shared.txt and add worker_new.txt".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Worktree,
                workspace_source: CollabWorkspaceSource::WorkingTree,
                base_branch: None,
                branch: None,
                cwd: Some(repo.to_string_lossy().into_owned()),
                notify_parent: false,
            },
        )
        .unwrap();
    let task1 = sp1["taskId"].as_str().unwrap().to_string();
    let wsid1 = sp1["sessionId"].as_str().unwrap().to_string();
    // Hold Worker #1 at Running with an in-memory adapter instead of depending on a real CLI process
    let _w1_rx = crate::hub::test_attach_mock_adapter(&hub, &wsid1, SessionStatus::Running);
    let wt1 = PathBuf::from(sp1["worktreePath"].as_str().unwrap());

    // Worker edits line 10 of `shared.txt` and creates an UNCOMMITTED untracked `worker_new.txt`
    std::fs::write(
        wt1.join("shared.txt"),
        "L1-parent-initial\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10-from-worker\n",
    )
    .unwrap();
    std::fs::write(wt1.join("worker_new.txt"), "brand new file\n").unwrap();

    // Concurrently, user makes ANOTHER unstaged edit at line 2 of `shared.txt` in parent!
    std::fs::write(
        repo.join("shared.txt"),
        "L1-parent-initial\nL2-user-concurrent\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\n",
    )
    .unwrap();

    // 1. `collab.diff` shows ONLY Worker's incremental delta (`shared.txt` + uncommitted `worker_new.txt`), NOT `staged.txt`
    let diff = hub.collab.diff_task(&hub, &caller, &task1, 40_000).unwrap();
    assert_eq!(diff["filesChanged"], 2);
    let mut diff_paths: Vec<&str> = diff["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    diff_paths.sort();
    assert_eq!(diff_paths, vec!["shared.txt", "worker_new.txt"]);
    assert!(diff["patch"].as_str().unwrap().contains("brand new file"));

    // 2. `collab.apply(dryRun: true)` via MCP previews cleanly without touching disk
    let dry = hub
        .console_mcp
        .external_call(
            &hub,
            hint.clone(),
            json!({
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": { "action": "collab.apply", "args": { "taskId": task1, "dryRun": true } }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(dry["isError"], false, "{dry:?}");
    assert_eq!(dry["structuredContent"]["dryRun"], true);
    assert_eq!(dry["structuredContent"]["applied"], false);
    assert!(!repo.join("worker_new.txt").exists());

    // 2b. Real `collab.apply` is refused while Worker #1 is still actively Running
    let while_running = hub
        .console_mcp
        .external_call(
            &hub,
            hint.clone(),
            json!({
                "id": 19,
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": { "action": "collab.apply", "args": { "taskId": task1 } }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(while_running["isError"], true, "must reject real apply while task is still running");

    // Settle Worker #1 cleanly so real apply is permitted
    hub.collab.on_turn_settled(&hub, &wsid1, None, false, false);

    // 3. Real `collab.apply`: merges cleanly, preserves staged index + unstaged edits + creates new file
    let applied = hub
        .console_mcp
        .external_call(
            &hub,
            hint.clone(),
            json!({
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": { "action": "collab.apply", "args": { "taskId": task1 } }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(applied["isError"], false, "{applied:?}");
    assert_eq!(applied["structuredContent"]["applied"], true);
    assert_eq!(applied["structuredContent"]["conflicts"], json!([]));

    let read_lf = |p: PathBuf| std::fs::read_to_string(p).unwrap().replace("\r\n", "\n");
    assert_eq!(read_lf(repo.join("worker_new.txt")), "brand new file\n");
    assert_eq!(
        read_lf(repo.join("shared.txt")),
        "L1-parent-initial\nL2-user-concurrent\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10-from-worker\n"
    );
    // Staged index AND unstaged edits in `staged.txt` are 100% untouched!
    assert_eq!(git_stdout(&repo, &["diff", "--cached"]), staged_diff_before);
    assert_eq!(read_lf(repo.join("staged.txt")), "staged-line\nunstaged-extra\n");

    // 4. Atomic conflict rollback: Worker #2 writes `clean_extra.txt` AND conflicts on `shared.txt` L1
    let sp2 = hub
        .collab
        .spawn_worker(
            &hub,
            &caller,
            SpawnWorkerInput {
                run_id: Some(sp1["runId"].as_str().unwrap().into()),
                run_title: None,
                title: Some("Worker 2 Conflict".into()),
                prompt: "Create conflict".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Worktree,
                workspace_source: CollabWorkspaceSource::WorkingTree,
                base_branch: None,
                branch: None,
                cwd: Some(repo.to_string_lossy().into_owned()),
                notify_parent: false,
            },
        )
        .unwrap();
    let task2 = sp2["taskId"].as_str().unwrap().to_string();
    let wsid2 = sp2["sessionId"].as_str().unwrap().to_string();
    let wt2 = PathBuf::from(sp2["worktreePath"].as_str().unwrap());
    std::fs::write(wt2.join("clean_extra.txt"), "should not leak on conflict\n").unwrap();
    std::fs::write(
        wt2.join("shared.txt"),
        "L1-worker2-conflict\nL2-user-concurrent\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10-from-worker\n",
    )
    .unwrap();
    hub.collab.on_turn_settled(&hub, &wsid2, None, false, false);

    // Parent also modifies line 1 differently
    let parent_before_conflict =
        "L1-parent-conflict\nL2-user-concurrent\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10-from-worker\n";
    std::fs::write(repo.join("shared.txt"), parent_before_conflict).unwrap();

    // Conflict via MCP returns `isError: true` with structured `conflicts` and MUST NOT cache idempotency!
    let conflict_mcp = hub
        .console_mcp
        .external_call(
            &hub,
            hint.clone(),
            json!({
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": {
                        "action": "collab.apply",
                        "args": { "taskId": task2, "idempotencyKey": "apply-task2-k1" }
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(conflict_mcp["isError"], true, "{conflict_mcp:?}");
    assert_eq!(conflict_mcp["structuredContent"]["applied"], false);
    assert_eq!(conflict_mcp["structuredContent"]["conflicts"][0]["path"], "shared.txt");
    // ZERO half-applied state: `clean_extra.txt` was NOT written, `shared.txt` & index untouched!
    assert!(!repo.join("clean_extra.txt").exists());
    assert_eq!(read_lf(repo.join("shared.txt")), parent_before_conflict);
    assert_eq!(git_stdout(&repo, &["diff", "--cached"]), staged_diff_before);

    // After resolving the conflict in parent, retrying with the SAME idempotencyKey succeeds cleanly!
    std::fs::write(
        repo.join("shared.txt"),
        "L1-parent-initial\nL2-user-concurrent\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10-from-worker\n",
    )
    .unwrap();
    let retry_ok = hub
        .console_mcp
        .external_call(
            &hub,
            hint,
            json!({
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "yi_call",
                    "arguments": {
                        "action": "collab.apply",
                        "args": { "taskId": task2, "idempotencyKey": "apply-task2-k1" }
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(retry_ok["isError"], false, "{retry_ok:?}");
    assert_eq!(retry_ok["structuredContent"]["applied"], true);
    assert!(repo.join("clean_extra.txt").exists());
}

#[tokio::test]
async fn notify_parent_auto_wakes_ai_parent_session_on_question() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let hub = test_hub_enabled();

    let parent = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            ..Default::default()
        })
        .unwrap();
    let parent_caller = CallerContext::from_session(
        parent.clone(),
        PathBuf::from(&parent.cwd),
        false,
        "c-parent".into(),
    );

    let sp = hub
        .collab
        .spawn_worker(
            &hub,
            &parent_caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: None,
                title: Some("Notify Worker".into()),
                prompt: "Ask parent a question".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Shared,
                workspace_source: CollabWorkspaceSource::Head,
                base_branch: None,
                branch: None,
                cwd: Some(cwd),
                notify_parent: true,
            },
        )
        .unwrap();
    let worker_sid = sp["sessionId"].as_str().unwrap().to_string();
    let meta = hub.info(&worker_sid).unwrap().collab.unwrap();

    // Attach a mock running adapter to `parent` so auto-wake delivery is deterministic and never spawns an external CLI.
    let mut parent_rx = crate::hub::test_attach_mock_adapter(&hub, &parent.id, SessionStatus::Idle);

    hub.collab
        .record_question(&hub, &meta, "Should we migrate v1?", vec![])
        .unwrap();

    // Case 1: Idle parent wakes immediately via AdapterCmd::Send with `<yi-collab-notify>`
    let woke_prompt = tokio::time::timeout(std::time::Duration::from_secs(3), parent_rx.recv())
        .await
        .expect("timed out waiting for parent auto-wake")
        .expect("parent mock channel closed");
    match woke_prompt {
        crate::adapters::AdapterCmd::Send(p) => {
            assert!(p.text.contains("<yi-collab-notify"), "unexpected wake prompt: {}", p.text);
            assert!(p.text.contains("Should we migrate v1?"), "unexpected wake prompt: {}", p.text);
        }
        other => panic!("expected AdapterCmd::Send for parent auto-wake, got {other:?}"),
    }

    // Case 2: Busy (`Running`) parent queues `<yi-collab-notify>` cleanly without interrupting its active turn
    let _busy_rx = crate::hub::test_attach_mock_adapter(&hub, &parent.id, SessionStatus::Running);
    hub.collab.on_turn_settled(&hub, &worker_sid, Some("error"), false, false);

    let mut queued = false;
    for _ in 0..50 {
        let info = hub.info(&parent.id).unwrap();
        if info
            .queued
            .iter()
            .any(|q| q.text.contains("<yi-collab-notify") && q.text.contains("status=\"failed\""))
        {
            queued = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(queued, "expected <yi-collab-notify> to queue cleanly while parent AI session is Running");

    // Case 3: Deleting an active Worker session notifies a Structured parent; Terminal-mode parents are skipped.
    let term_parent = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            mode: Some(yi_proto::SessionMode::Terminal),
            cwd: parent.cwd.clone(),
            ..Default::default()
        })
        .unwrap();
    let mut term_parent_rx =
        crate::hub::test_attach_mock_adapter(&hub, &term_parent.id, SessionStatus::Idle);
    let term_caller = CallerContext::from_session(
        term_parent.clone(),
        PathBuf::from(&term_parent.cwd),
        false,
        "c-term-parent".into(),
    );
    let sp_term = hub
        .collab
        .spawn_worker(
            &hub,
            &term_caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: None,
                title: Some("Term Parent Worker".into()),
                prompt: "Close test".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Shared,
                workspace_source: CollabWorkspaceSource::Head,
                base_branch: None,
                branch: None,
                cwd: Some(parent.cwd.clone()),
                notify_parent: true,
            },
        )
        .unwrap();
    let term_worker_sid = sp_term["sessionId"].as_str().unwrap().to_string();
    hub.collab.on_session_deleted(&hub, &term_worker_sid);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(
        term_parent_rx.try_recv().is_err(),
        "Terminal-mode parent must NOT receive <yi-collab-notify> XML"
    );
}

#[tokio::test]
async fn review_fixes_collab_queueing_cursor_order_blocked_self_replace_and_run_root_check() {
    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();

    let mut settings = yi_proto::DaemonSettings::default();
    settings.console_mcp.external.enabled = true;
    settings.console_mcp.external.allowed_roots = vec![repo_a.to_string_lossy().into_owned()];
    settings.console_mcp.external.principals = vec![yi_proto::ExternalMcpPrincipal {
        id: "ops".into(),
        enabled: true,
        max_tier: yi_proto::ExternalMcpTier::Operator,
        ..Default::default()
    }];
    let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings.clone());
    crate::hub::test_hold_launches(&hub);

    let ext_ops = resolve_external_caller(
        &hub,
        &settings,
        &ExternalConnectHint {
            principal_slug: Some("ops".into()),
            connection_id: "c-ops".into(),
            cwd: Some(repo_a.to_string_lossy().into_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let caller = CallerContext::External(Box::new(ext_ops));

    // Spawn 6 tasks to hit MAX_ACTIVE_WORKERS_PER_COORDINATOR (6), testing ri-4 blocked self-replace!
    let mut run_id = String::new();
    let mut task_ids = Vec::new();
    let mut worker_sids = Vec::new();
    for i in 0..6 {
        let sp = hub
            .collab
            .spawn_worker(
                &hub,
                &caller,
                SpawnWorkerInput {
                    run_id: (!run_id.is_empty()).then(|| run_id.clone()),
                    run_title: Some("Cap Run".into()),
                    title: Some(format!("W{i}")),
                    prompt: "Work".into(),
                    agent: Some("claude".into()),
                    model: None,
                    effort: None,
                    permission_mode: None,
                    read_only: false,
                    read_scope: CollabReadScope::None,
                    workspace_mode: CollabWorkspaceMode::Shared,
                    workspace_source: CollabWorkspaceSource::Head,
                    base_branch: None,
                    branch: None,
                    cwd: Some(repo_a.to_string_lossy().into_owned()),
                    notify_parent: false,
                },
            )
            .unwrap();
        run_id = sp["runId"].as_str().unwrap().to_string();
        task_ids.push(sp["taskId"].as_str().unwrap().to_string());
        worker_sids.push(sp["sessionId"].as_str().unwrap().to_string());
        // ri-2: returned cursor is monotonic and matches the emitted `spawned` event
        assert!(sp["cursor"].as_u64().unwrap() >= (i as u64 + 1));
    }

    // ri-1: `collab.reply` & `collab.send` queue cleanly on a `Running` Worker instead of colliding
    let w0_sid = &worker_sids[0];
    let w0_info = hub.info(w0_sid).unwrap();
    let w0_meta = w0_info.collab.clone().unwrap();
    let mut w0_rx = crate::hub::test_attach_mock_adapter(&hub, w0_sid, SessionStatus::Running);

    let q_res = hub
        .collab
        .record_question(&hub, &w0_meta, "Need clarification?", vec![])
        .unwrap();
    let qid = q_res["questionId"].as_str().unwrap().to_string();
    let rep = hub
        .collab
        .reply_to_question(&hub, &caller, Some(&qid), None, "Proceed with v2")
        .unwrap();
    assert_eq!(rep["ok"], true);
    assert!(
        hub.info(w0_sid)
            .unwrap()
            .queued
            .iter()
            .any(|q| q.text.contains("Proceed with v2")),
        "collab.reply must queue cleanly while Worker session is still Running"
    );

    let send_res = hub
        .collab
        .send_to_task(&hub, &caller, &task_ids[0], "Also add tests")
        .unwrap();
    assert_eq!(send_res["ok"], true);
    assert!(
        hub.info(w0_sid)
            .unwrap()
            .queued
            .iter()
            .any(|q| q.text.contains("Also add tests")),
        "collab.send must queue cleanly while Worker session is still Running"
    );

    // ri-4: Mark task 0 `Blocked`, then `collab.retry` MUST succeed even at 6/6 active cap AND interrupt old Worker!
    hub.collab
        .record_report(&hub, &w0_info, &w0_meta, "blocked", "Stuck on schema", vec![])
        .unwrap();
    let retry = hub
        .collab
        .retry_task(
            &hub,
            &caller,
            RetryTaskInput {
                task_id: task_ids[0].clone(),
                prompt: Some("Retry with v2 schema".into()),
                agent: None,
                model: None,
                effort: None,
            },
        )
        .unwrap();
    assert_eq!(retry["attemptNo"], 2);
    let retry_sid = retry["sessionId"].as_str().unwrap().to_string();
    assert!(
        hub.info(&retry_sid).unwrap().ai_dispatched,
        "collab.retry worker must set ai_dispatched = true"
    );
    assert!(!hub.info(&retry_sid).unwrap().user_taken_over);
    // Old Blocked worker must have received AdapterCmd::Interrupt
    let mut saw_interrupt = false;
    while let Ok(cmd) = w0_rx.try_recv() {
        if matches!(cmd, crate::adapters::AdapterCmd::Interrupt) {
            saw_interrupt = true;
            break;
        }
    }
    assert!(saw_interrupt, "retiring a Blocked attempt via collab.retry must interrupt its old Worker");

    // ri-9: External Operator with `allowedRoots=[repo_a]` CANNOT access a Run whose `base_cwd` is `repo_b`
    let foreign_run = CollabRun {
        id: "run-outside-root".into(),
        title: "Outside Run".into(),
        principal_id: "ext:ops".into(),
        parent_session_id: None,
        hub_session_id: None,
        base_cwd: repo_b.to_string_lossy().into_owned(),
        status: CollabRunStatus::Active,
        created_at: 1,
        updated_at: 1,
        archived_at: None,
    };
    hub.store.save_collab_run(&foreign_run).unwrap();
    assert!(
        hub.collab.get_status(&hub, &caller, Some(&foreign_run.id), true, 20).is_err(),
        "load_authorized_run must enforce allowedRoots on run.base_cwd"
    );
    let listed = hub.collab.get_status(&hub, &caller, None, true, 20).unwrap();
    assert!(
        !listed["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["runId"] == foreign_run.id),
        "get_status list must filter out runs outside allowedRoots: {listed:?}"
    );
}

#[tokio::test]
async fn collab_spawn_retry_send_and_reply_keep_workers_silent_and_preserve_parent() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    let hub = test_hub_enabled();
    let parent = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: repo.to_string_lossy().into_owned(),
            title: Some("Human Coordinator".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!parent.ai_dispatched);
    let _parent_rx = crate::hub::test_attach_mock_adapter(&hub, &parent.id, SessionStatus::Idle);
    let caller = CallerContext::from_session(parent.clone(), repo.clone(), false, "c-coord".into());

    // 1) collab.spawn creates ai_dispatched == true worker; TurnEnd is silent.
    let sp = hub
        .collab
        .spawn_worker(
            &hub,
            &caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: Some("Silent Collab".into()),
                title: Some("Worker 1".into()),
                prompt: "Implement feature".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::None,
                workspace_mode: CollabWorkspaceMode::Shared,
                workspace_source: CollabWorkspaceSource::Head,
                base_branch: None,
                branch: None,
                cwd: Some(repo.to_string_lossy().into_owned()),
                notify_parent: true,
            },
        )
        .unwrap();
    let task_id = sp["taskId"].as_str().unwrap().to_string();
    let worker_sid = sp["sessionId"].as_str().unwrap().to_string();
    let worker_info = hub.info(&worker_sid).unwrap();
    assert!(worker_info.ai_dispatched);
    assert!(!worker_info.user_taken_over);

    // 2) collab.send & collab.reply deliver turn 2 without setting user_taken_over; TurnEnd stays silent.
    let mut worker_rx = crate::hub::test_attach_mock_adapter(&hub, &worker_sid, SessionStatus::Idle);
    hub.collab
        .send_to_task(&hub, &caller, &task_id, "Follow-up instruction")
        .unwrap();
    assert!(matches!(worker_rx.try_recv(), Ok(crate::adapters::AdapterCmd::Send(_))));
    assert!(!hub.info(&worker_sid).unwrap().user_taken_over);

    let mut bus_w = hub.bus.subscribe();
    hub.emit(
        &worker_sid,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    while let Ok(msg) = bus_w.try_recv() {
        assert_ne!(msg.method, yi_proto::methods::EV_NOTIFY, "collab worker TurnEnd must remain silent");
    }

    let worker_meta = hub.info(&worker_sid).unwrap().collab.unwrap();
    let q_res = hub
        .collab
        .record_question(&hub, &worker_meta, "Need confirmation?", vec![])
        .unwrap();
    let qid = q_res["questionId"].as_str().unwrap().to_string();
    hub.collab
        .reply_to_question(&hub, &caller, Some(&qid), None, "Go ahead")
        .unwrap();
    assert!(matches!(worker_rx.try_recv(), Ok(crate::adapters::AdapterCmd::Send(_))));
    assert!(!hub.info(&worker_sid).unwrap().user_taken_over);

    // 3) Worker completion notifying parent never silences the human parent session.
    let latest_worker = hub.info(&worker_sid).unwrap();
    hub.collab
        .record_report(&hub, &latest_worker, &worker_meta, "done", "Finished", vec![])
        .unwrap();
    // Wait briefly for spawn_blocking parent wake message if scheduled.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let parent_after = hub.info(&parent.id).unwrap();
    assert!(!parent_after.ai_dispatched);
    assert!(!parent_after.suppresses_completion_notice());
    let mut bus_p = hub.bus.subscribe();
    hub.emit(
        &parent.id,
        0,
        yi_proto::EventBody::TurnEnd {
            stop_reason: Some("end_turn".into()),
            model: None,
        },
    );
    let mut parent_notified = false;
    while let Ok(msg) = bus_p.try_recv() {
        if msg.method == yi_proto::methods::EV_NOTIFY
            && msg.params["sessionId"] == parent.id
            && msg.params["kind"] == "turn_end"
        {
            parent_notified = true;
        }
    }
    assert!(parent_notified, "human parent woken by collab notify must still emit TurnEnd EV_NOTIFY");
}

#[tokio::test]
async fn external_collaborator_bound_to_parent_with_notes_never_inherits_client_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let hub = test_hub_enabled();

    let parent = hub
        .create(CreateParams {
            agent: Some("claude".into()),
            tool: "claude".into(),
            cwd: cwd.clone(),
            client_mcp: vec![yi_proto::ClientMcp {
                name: "yi_notes".into(),
                client_id: "desktop-1".into(),
                tools: vec![json!({"name": "notes_guide"}), json!({"name": "notes_call"})],
                offline: Default::default(),
                instructions: Some("Save deliverables to yi_notes.".into()),
            }],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(parent.client_mcp.len(), 1);

    // 1) External Collaborator bound to `parent` via --session must NEVER inherit parent's yi_notes
    let hint_ext = ExternalConnectHint {
        principal_slug: Some("ext-collab".into()),
        client_name: Some("External Collaborator".into()),
        connection_id: "c-ext".into(),
        cwd: Some(cwd.clone()),
        anchor_session_id: Some(parent.id.clone()),
        ..Default::default()
    };
    let ext_req = json!({
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "yi_call",
            "arguments": {
                "action": "collab.spawn",
                "args": {
                    "agent": "claude",
                    "title": "External worker",
                    "prompt": "Inspect codebase.",
                    "workspaceMode": "shared"
                }
            }
        }
    });
    let ext_res = hub
        .console_mcp
        .external_call(&hub, hint_ext, ext_req)
        .await
        .unwrap();
    assert_eq!(ext_res["isError"], false, "{ext_res:?}");
    let ext_sid = ext_res["structuredContent"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let ext_worker = hub.info(&ext_sid).unwrap();
    assert!(
        ext_worker.client_mcp.is_empty(),
        "external MCP collaborator worker must not inherit parent yi_notes: {:?}",
        ext_worker.client_mcp
    );

    // 2) In-session parent Coordinator spawning a Worker DOES inherit yi_notes (with instructions stripped)
    let parent_caller = CallerContext::from_session(
        parent.clone(),
        PathBuf::from(&parent.cwd),
        false,
        "c-main".into(),
    );
    let in_res = hub
        .collab
        .spawn_worker(
            &hub,
            &parent_caller,
            SpawnWorkerInput {
                run_id: None,
                run_title: None,
                title: Some("In-session worker".into()),
                prompt: "Inspect codebase.".into(),
                agent: Some("claude".into()),
                model: None,
                effort: None,
                permission_mode: None,
                read_only: false,
                read_scope: CollabReadScope::Parent,
                workspace_mode: CollabWorkspaceMode::Shared,
                workspace_source: CollabWorkspaceSource::Head,
                base_branch: None,
                branch: None,
                cwd: Some(cwd.clone()),
                notify_parent: false,
            },
        )
        .unwrap();
    let in_sid = in_res["sessionId"].as_str().unwrap().to_string();
    let in_worker = hub.info(&in_sid).unwrap();
    assert_eq!(in_worker.client_mcp.len(), 1);
    assert_eq!(in_worker.client_mcp[0].name, "yi_notes");
    assert_eq!(in_worker.client_mcp[0].instructions, None);

    for sid in [&parent.id, &ext_sid, &in_sid] {
        hub.clients.forget(sid);
    }
}
