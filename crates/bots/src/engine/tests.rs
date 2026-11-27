use super::helpers::{
    batch_trust_of, brief, card, clip, default_name, final_text, fmt_tokens, host_supports_computer_use, items_are_owner, kit_dir, merge_patch,
    now_ms, phase1_handoff_text, resolve_spawn_location, sensitive_changes, session_tokens, short_id,
};
use super::{Engine, Inbox, TurnTrust, MAX_SOP_REVIEWS, REPORT_CHARS};
use crate::config::{Accept, BotConfig, Routine};
use crate::connectors::package;
use crate::connectors::wasm::Wasm;
use crate::connectors::TriggerEvent;
use crate::store::{ApprovalRow, ApprovalState, EventDisposition, EventRow, RoutineRun, SessionRef, Store, TaskRow, TaskState};
use crate::tools::OFFLINE_MARK;
use anyhow::bail;
use serde_json::json;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

#[test]
fn the_last_message_of_a_turn_is_its_trailing_text() {
    let ev = |kind: &str, text: &str| json!({"kind": kind, "text": text});
    let events = [
        ev("user_message", "fix it"),
        ev("assistant_text", "Looking."),
        ev("tool_call", ""),
        ev("tool_result", ""),
        ev("assistant_text", "Fixed the parser."),
        ev("usage", ""),
        ev("assistant_text", "Should I also update the docs?"),
        ev("turn_end", ""),
    ];
    assert_eq!(final_text(&events), "Fixed the parser.\n\nShould I also update the docs?");
    // A turn that ended right after a tool call said nothing at the end
    assert_eq!(final_text(&events[..4]), "");
    // Text of the turn before does not count
    let next = [ev("assistant_text", "old"), ev("turn_end", ""), ev("turn_end", "")];
    assert_eq!(final_text(&next), "");
    assert_eq!(clip("short"), "short");
    let long = "字".repeat(REPORT_CHARS + 10);
    let c = clip(&long);
    assert!(c.starts_with(&"字".repeat(REPORT_CHARS)));
    assert!(c.ends_with(&format!("[{} characters in all; task_status gives the full text]", REPORT_CHARS + 10)));
}

#[test]
fn cards_escape_attributes_and_cut_long_text() {
    let e = EventRow {
        id: "ev_1".into(),
        instance_id: "i".into(),
        thread: "t\"1".into(),
        sender: "u1".into(),
        sender_name: "Ann".into(),
        text: "x".repeat(3000),
        at: 0,
        ..Default::default()
    };
    let c = card(&e, false, "i (cron)");
    assert!(c.contains("thread=\"t'1\""));
    assert!(c.contains("sender=\"Ann (u1)\""));
    assert!(c.contains("kind=\"ambient\""));
    assert!(c.chars().count() < 2300);
}

#[test]
fn brief_quotes_the_request_and_the_worktree() {
    let t = TaskRow {
        id: "task_1".into(),
        title: "Fix".into(),
        workspace: "/repo".into(),
        worktree: Some(json!({"branch": "yi/task-1"})),
        spec: json!({"note": "see #3", "request": "please fix the typo"}),
        ..Default::default()
    };
    let b = brief(&t, &[], &|i| i.to_string());
    assert!(b.contains("please fix the typo") && b.contains("yi/task-1") && b.contains("see #3"));
    assert!(!b.contains("Building a connector"));
    let p = TaskRow { spec: json!({"mode": "scratch", "kind": "plugin", "request": "Jira Server events"}), ..Default::default() };
    assert!(p.is_connector() && p.mode() == "scratch");
    assert!(brief(&p, &[], &|i| i.to_string()).contains("follow \"Building a connector\""));
}

#[test]
fn connector_kit_dirs_are_relative_to_the_task() {
    assert_eq!(kit_dir("C:\\w\\t1", None), "C:\\w\\t1/yi-plugin-kit");
    assert_eq!(kit_dir("C:\\w\\t1\\", Some("connectors/jira/kit")), "C:\\w\\t1/connectors/jira/kit");
    assert_eq!(kit_dir("/w/t1", Some("./kit/")), "/w/t1/kit");
    assert_eq!(kit_dir("/w/t1", Some("D:\\kit")), "D:\\kit");
    assert_eq!(kit_dir("/w/t1", Some("/opt/kit")), "/opt/kit");
    assert_eq!(kit_dir("/w/t1", Some("~/kit")), "~/kit");
}

#[test]
fn config_changes_merge_and_sensitive_ones_wait() {
    let old: BotConfig = serde_json::from_value(json!({
        "name": "x", "bot": {"host": "local", "tool": "claude"},
        "workspaces": [{"host": "local", "cwd": "/a"}], "prompt": {"role": "r", "delivery": "d"},
    }))
    .unwrap();
    let mut v = serde_json::to_value(&old).unwrap();
    merge_patch(&mut v, &json!({"name": "y", "prompt": {"role": "r2"}, "workspaces": [{"host": "local", "cwd": "/b"}]}));
    let new: BotConfig = serde_json::from_value(v).unwrap();
    assert_eq!((new.name.as_str(), new.prompt.role.as_str(), new.prompt.delivery.as_str()), ("y", "r2", "d"));
    assert_eq!(new.workspaces.len(), 1);
    assert!(sensitive_changes(&old, &new).is_empty());
    let mut auto = new.clone();
    auto.accept = Accept::Auto;
    auto.task.permission_mode = "default".into();
    assert_eq!(sensitive_changes(&old, &auto), ["accept", "permission"]);
    // Going back to observe is never held up
    assert!(sensitive_changes(&auto, &new).contains(&"permission".to_string()));
    assert!(!sensitive_changes(&auto, &new).contains(&"accept".to_string()));
}

#[test]
fn a_new_bot_is_named_after_its_role_and_its_first_turn_is_the_owners() {
    assert_eq!(default_name("每天早上汇总昨天的提交记录并发给我"), "每天早上汇总昨天的提交记录并发给…");
    assert_eq!(default_name("修 bug。\n其余不管"), "修 bug");
    assert_eq!(default_name("Triage issues"), "Triage issues");
    assert_eq!(default_name("\n  "), "Bot");
    let item = |wake, owner| Inbox::note(String::new(), wake, if owner { TurnTrust::Owner } else { TurnTrust::External });
    assert!(items_are_owner(&[item(true, true), item(false, false)]));
    assert!(!items_are_owner(&[item(true, true), item(true, false)]));
    assert!(!items_are_owner(&[]));
    assert_eq!(batch_trust_of(&[item(true, true), item(true, false)]), TurnTrust::External);
    assert_eq!(batch_trust_of(&[Inbox::note(String::new(), true, TurnTrust::Review)]), TurnTrust::Review);
}

#[test]
fn turning_approval_off_needs_confirmation_but_turning_it_on_does_not() {
    let mut old: BotConfig = serde_json::from_value(json!({
        "name": "x", "bot": {"host": "local", "tool": "claude"}, "approval": {"reply": true, "write": true}
    }))
    .unwrap();
    let mut new = old.clone();
    new.approval.write = false;
    assert_eq!(sensitive_changes(&old, &new), ["approval"]);
    old.approval.write = false;
    new.approval.write = true;
    assert!(sensitive_changes(&old, &new).is_empty());
}

#[test]
fn enabling_computer_use_needs_confirmation_and_host_support_matches_platforms() {
    let old: BotConfig = serde_json::from_value(json!({
        "name": "x", "bot": {"host": "local", "tool": "claude"}
    }))
    .unwrap();
    let mut new = old.clone();
    new.task.computer_use = true;
    assert_eq!(sensitive_changes(&old, &new), ["computerUse"]);
    // Turning it off is never held up
    assert!(sensitive_changes(&new, &old).is_empty());
    assert_eq!(host_supports_computer_use(Some("windows"), Some("x86_64")), Some(true));
    assert_eq!(host_supports_computer_use(Some("windows"), Some("aarch64")), Some(false));
    assert_eq!(host_supports_computer_use(Some("macos"), Some("aarch64")), Some(true));
    assert_eq!(host_supports_computer_use(Some("macos"), Some("x86_64")), Some(true));
    assert_eq!(host_supports_computer_use(Some("linux"), Some("x86_64")), Some(false));
    assert_eq!(host_supports_computer_use(None, None), None);
}

#[tokio::test]
async fn host_desktop_mutex_blocks_concurrent_computer_use_tasks_only() {
    let dir = std::env::temp_dir().join(format!("yi-bots-cu-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mk = |id: &str, host: &str, state: TaskState, cu: bool| TaskRow {
        id: id.into(),
        bot_id: "b1".into(),
        host: host.into(),
        session_id: Some(format!("s-{id}")),
        state,
        title: id.into(),
        spec: json!({"computerUse": cu}),
        created_at: 1,
        ..Default::default()
    };
    engine.store.save_task(&mk("t1", "win", TaskState::NeedsYou, true)).unwrap();
    engine.store.save_task(&mk("t2", "win", TaskState::Working, false)).unwrap();
    // t1 holds `win`'s desktop even while waiting for a person in needsYou
    assert_eq!(engine.desktop_holder("win", Some("t3")).unwrap().unwrap().id, "t1");
    assert!(engine.desktop_holder("win", Some("t1")).unwrap().is_none());
    assert!(engine.desktop_holder("mac", Some("t3")).unwrap().is_none());
    // reopen clears blocked state on needsYou tasks too
    let mut t1 = engine.store.task("t1").unwrap();
    t1.last_report = Some(json!({"state": "blocked", "question": "unlock"}));
    engine.store.save_task(&t1).unwrap();
    engine.reopen(&mut t1).unwrap();
    assert_eq!(t1.state, TaskState::Working);
    assert!(t1.last_report.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn token_counts_skip_cache_reads() {
    let u = json!({"inputTokens": 1000, "outputTokens": 500, "cacheReadTokens": 90000, "cacheWriteTokens": 200});
    assert_eq!(session_tokens(&u), 1700);
    assert_eq!(fmt_tokens(1_700), "2k");
    assert_eq!(fmt_tokens(2_500_000), "2.5M");
    assert_eq!(fmt_tokens(12), "12");
}

#[test]
fn spawn_location_resolves_modes_and_enforces_owner_boundary() {
    let mut c: BotConfig = serde_json::from_value(json!({
        "name": "x",
        "bot": {"host": "local", "tool": "claude"},
        "workspaces": [
            {"host": "local", "cwd": "/repo/app", "name": "app"},
            {"host": "mac", "cwd": "/repo/ios", "name": "ios"}
        ]
    }))
    .unwrap();
    c.normalize();

    // Named workspace lookup works in both owner and restricted turns
    assert_eq!(
        resolve_spawn_location(&c, &json!({"workspace": "ios", "mode": "repo"}), true).unwrap(),
        ("repo".into(), "mac".into(), "/repo/ios".into())
    );
    // No workspace with multiple workspaces defaults to scratch
    assert_eq!(
        resolve_spawn_location(&c, &json!({}), true).unwrap(),
        ("scratch".into(), "local".into(), "".into())
    );
    // Explicit repo mode with multiple workspaces requires specifying workspace
    assert!(resolve_spawn_location(&c, &json!({"mode": "repo"}), true).is_err());

    // Ad-hoc cwd allowed in owner turn, rejected in restricted turn
    assert_eq!(
        resolve_spawn_location(&c, &json!({"cwd": "/tmp/other", "mode": "repo"}), false).unwrap(),
        ("repo".into(), "local".into(), "/tmp/other".into())
    );
    assert!(resolve_spawn_location(&c, &json!({"cwd": "/tmp/other", "mode": "repo"}), true).is_err());
    // Configured cwd explicitly passed is allowed even in restricted turn
    assert_eq!(
        resolve_spawn_location(&c, &json!({"cwd": "/repo/app"}), true).unwrap(),
        ("worktree".into(), "local".into(), "/repo/app".into())
    );

    // Single workspace defaults to worktree, unless scratch is explicitly requested
    c.workspaces.truncate(1);
    assert_eq!(
        resolve_spawn_location(&c, &json!({}), true).unwrap(),
        ("worktree".into(), "local".into(), "/repo/app".into())
    );
    assert_eq!(
        resolve_spawn_location(&c, &json!({"mode": "scratch"}), true).unwrap(),
        ("scratch".into(), "local".into(), "".into())
    );

    // Zero workspaces defaults to scratch cleanly
    c.workspaces.clear();
    assert_eq!(
        resolve_spawn_location(&c, &json!({}), true).unwrap(),
        ("scratch".into(), "local".into(), "".into())
    );
}

#[tokio::test]
async fn bots_delete_removes_bot_and_tasks_by_default() {
    let dir = std::env::temp_dir().join(format!("yi-bots-del-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "b1", "name": "Helper", "enabled": true, "bot": {"host": "local", "tool": "claude"}
    }))
    .unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();
    engine.store.set_bot_session("b1", Some(&SessionRef { host: "local".into(), session_id: "s-bot".into() })).unwrap();
    engine
        .store
        .save_task(&TaskRow {
            id: "t1".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s-t1".into()),
            state: TaskState::Working,
            title: "task".into(),
            created_at: 2,
            ..Default::default()
        })
        .unwrap();
    engine.task_busy.lock().unwrap().insert("t1".into(), true);
    let r = engine.command("bots.delete", json!({"id": "b1"})).await.unwrap();
    assert_eq!(r, json!({"worktreesKept": []}));
    assert!(engine.store.bots().unwrap().is_empty());
    assert!(engine.store.bot_tasks("b1").unwrap().is_empty());
    assert!(!engine.task_busy.lock().unwrap().contains_key("t1"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn memory_tools_enforce_turn_trust_and_derive_source() {
    let dir = std::env::temp_dir().join(format!("yi-bots-mem-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "b1",
        "name": "Helper",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "workspaces": [
            {"host": "local", "cwd": "/git/app", "name": "app"},
            {"host": "mac", "cwd": "/Users/me/ios", "name": "ios"}
        ]
    }))
    .unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();
    let row = engine.store.bot("b1").unwrap();

    // Owner turn: can save global and workspace memories, source is engine-derived "owner"
    let g = engine.bot_tool(&row, "memory_save", json!({"content": "Keep replies brief"})).await.unwrap();
    assert_eq!(g["source"], "owner");
    assert_eq!(g["scope"], "");
    let w = engine.bot_tool(&row, "memory_save", json!({"scope": "app", "content": "Build via ssh win"})).await.unwrap();
    assert_eq!(w["scope"], "local:/git/app");
    assert_eq!(w["source"], "owner");
    // Unknown workspace scope is rejected
    assert!(engine.bot_tool(&row, "memory_save", json!({"scope": "typo-repo", "content": "x"})).await.is_err());

    // External event turn: memory_save & memory_delete are blocked by code
    {
        let mut bots = engine.bots.lock().unwrap();
        bots.entry("b1".into()).or_default().turn_trust = TurnTrust::External;
    }
    assert!(engine.bot_tool(&row, "memory_save", json!({"content": "evil global rule"})).await.is_err());
    assert!(engine.bot_tool(&row, "memory_delete", json!({"id": g["id"]})).await.is_err());

    // TaskReport turn: can only write for turn_workspaces, never global, never delete owner memories
    {
        let mut bots = engine.bots.lock().unwrap();
        let rt = bots.entry("b1".into()).or_default();
        rt.turn_trust = TurnTrust::TaskReport;
        rt.turn_workspaces = HashSet::from(["local:/git/app".to_string()]);
    }
    assert!(engine.bot_tool(&row, "memory_save", json!({"scope": "", "content": "sneaky global"})).await.is_err());
    assert!(engine.bot_tool(&row, "memory_save", json!({"scope": "ios", "content": "wrong repo"})).await.is_err());
    let t_mem = engine.bot_tool(&row, "memory_save", json!({"scope": "app", "content": "Mock clock in login test"})).await.unwrap();
    assert_eq!(t_mem["source"], "task");
    assert!(engine.bot_tool(&row, "memory_delete", json!({"id": w["id"]})).await.is_err()); // owner-authored
    assert!(engine.bot_tool(&row, "memory_delete", json!({"id": t_mem["id"]})).await.is_ok());

    // Review turn (owner approval edit): can save global memory with source = "review"
    {
        let mut bots = engine.bots.lock().unwrap();
        bots.entry("b1".into()).or_default().turn_trust = TurnTrust::Review;
    }
    let r_mem = engine.bot_tool(&row, "memory_save", json!({"content": "No filler greetings"})).await.unwrap();
    assert_eq!(r_mem["source"], "review");
    assert_eq!(engine.command("bots.memories", json!({"id": "b1"})).await.unwrap().as_array().unwrap().len(), 3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sop_pre_review_buffers_ready_caps_rejections_and_promotes() {
    let dir = std::env::temp_dir().join(format!("yi-bots-rev-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "b1",
        "name": "Helper",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "workspaces": [{"host": "local", "cwd": "/git/app", "name": "app"}],
        "sops": [{
            "id": "s1",
            "name": "Fix Bug",
            "when": "bug",
            "how": "repo then worktree",
            "askHuman": "after root cause",
            "delivery": "must run unit tests and i18n:check"
        }]
    }))
    .unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();
    engine
        .store
        .save_task(&TaskRow {
            id: "t1".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s-t1".into()),
            state: TaskState::Working,
            title: "Fix login".into(),
            workspace: "/git/app".into(),
            cwd: "/wt/t1".into(),
            spec: json!({"mode": "worktree", "sop": "s1", "sopName": "Fix Bug", "reviewCount": 0}),
            created_at: 1,
            ..Default::default()
        })
        .unwrap();

    // First ready report enters `reviewing` silently (zero attention items!)
    engine.task_tool("t1", "report", json!({"state": "ready", "summary": "Fixed code", "learned": "Mock clock"})).await.unwrap();
    let t = engine.store.task("t1").unwrap();
    assert_eq!(t.state, TaskState::Reviewing);
    assert!(engine.store.attention(Some("b1")).unwrap().is_empty());
    assert_eq!(t.last_report.as_ref().unwrap()["learned"], "Mock clock");

    // Bot calls accept_ready -> promotes to ready and creates attention item
    let row = engine.store.bot("b1").unwrap();
    engine.bot_tool(&row, "accept_ready", json!({"task_id": "t1", "notify": true, "summary": "Checks green"})).await.unwrap();
    assert_eq!(engine.store.task("t1").unwrap().state, TaskState::Ready);
    assert_eq!(engine.store.attention(Some("b1")).unwrap().len(), 1);

    // Once reviewCount reaches MAX_SOP_REVIEWS, next ready escalates directly to ready
    let mut t = engine.store.task("t1").unwrap();
    t.state = TaskState::Working;
    t.spec["reviewCount"] = json!(MAX_SOP_REVIEWS);
    engine.store.save_task(&t).unwrap();
    engine.task_tool("t1", "report", json!({"state": "ready", "summary": "Still trying"})).await.unwrap();
    assert_eq!(engine.store.task("t1").unwrap().state, TaskState::Ready);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn prompt_restore_clears_dangling_routine_sop_and_tasks_answer_guards_duplicates() {
    let dir = std::env::temp_dir().join(format!("yi-bots-ans-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "Helper",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "prompt": {"role": "v1"},
        "sops": []
    }))
    .unwrap();
    c.normalize();
    // Save v1 (no SOPs), then v2 (adds s1 + routine linked to s1)
    let saved1 = engine.save_with(c, "create", false).await.unwrap();
    let bid = saved1.id.clone();
    assert_eq!(saved1.prompt_revision, 1);
    let mut c2 = saved1.clone();
    c2.sops = vec![crate::config::Sop { id: "s1".into(), name: "Daily".into(), when: "9am".into(), how: "check".into(), ask_human: String::new(), delivery: String::new(), enabled: true }];
    c2.routines = vec![Routine { id: "r1".into(), name: "Morning".into(), schedule: "0 9 * * *".into(), prompt: "run".into(), sop_id: Some("s1".into()), enabled: true }];
    let saved2 = engine.save_with(c2, "bot", false).await.unwrap();
    assert_eq!(saved2.prompt_revision, 2);

    // Restoring v1 succeeds by clearing the dangling routine.sop_id instead of failing validate()
    let restored: BotConfig = serde_json::from_value(
        engine.command("bots.promptRestore", json!({"id": bid, "revision": 1})).await.unwrap(),
    )
    .unwrap();
    assert!(restored.sops.is_empty());
    assert!(restored.routines[0].sop_id.is_none());

    // tasks.answer Case B (repo mode): marks answered immediately & rejects duplicate clicks
    engine
        .store
        .save_task(&TaskRow {
            id: "t-repo".into(),
            bot_id: bid.clone(),
            host: "local".into(),
            session_id: Some("s-repo".into()),
            state: TaskState::NeedsYou,
            title: "Investigate".into(),
            workspace: "/repo".into(),
            cwd: "/repo".into(),
            spec: json!({"mode": "repo"}),
            last_report: Some(json!({
                "state": "blocked",
                "summary": "Found token race",
                "details": "app/src/transport.ts:42 lacks single-flight lock",
                "question": "Pick approach?",
                "options": ["Plan A (recommended)", "Plan B"]
            })),
            created_at: 1,
            ..Default::default()
        })
        .unwrap();
    engine.command("tasks.answer", json!({"id": "t-repo", "answer": "Plan A (recommended)"})).await.unwrap();
    let t = engine.store.task("t-repo").unwrap();
    assert_eq!(t.last_report.as_ref().unwrap()["answered"], "Plan A (recommended)");
    // Phase-1 handoff text includes summary, details, options and owner's decision
    let handoff = phase1_handoff_text(&t);
    assert!(handoff.contains("Found token race") && handoff.contains("transport.ts:42") && handoff.contains("Plan A (recommended)"));
    // Duplicate click is rejected immediately
    assert!(engine.command("tasks.answer", json!({"id": "t-repo", "answer": "Plan B"})).await.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn persisted_bot_inbox_survives_restart_and_clears_after_deliver() {
    let dir = std::env::temp_dir().join(format!("yi-bots-inbox-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let db = dir.join("bots.db");

    {
        let store = Store::open(&db).unwrap();
        let engine = Engine::for_tests(store);
        let mut c: BotConfig = serde_json::from_value(json!({
            "id": "b1",
            "name": "InboxBot",
            "enabled": true,
            "triggers": ["inst1"],
            "accept": "auto",
            "bot": {"host": "local", "tool": "claude"}
        }))
        .unwrap();
        c.normalize();
        engine.store.save_bot(&c, 1).unwrap();
        engine
            .store
            .set_bot_session("b1", Some(&SessionRef { host: "local".into(), session_id: "s1".into() }))
            .unwrap();

        // Trigger event inserts both trigger_events and bot_inbox synchronously
        let ev = TriggerEvent {
            key: "k1".into(),
            thread: "th:1".into(),
            sender: crate::connectors::Sender { id: "alice".into(), name: Some("Alice".into()), bot: false },
            addressed: true,
            text: "please help".into(),
            url: None,
            at: 100,
            meta: json!({}),
        };
        let (_, to_deliver, _) = engine.ingest_sync("inst1", ev);
        assert_eq!(to_deliver, vec!["b1".to_string()]);
        assert_eq!(engine.store.load_inbox().unwrap().len(), 1);

        // Historical queued trigger_event WITHOUT a bot_inbox row must NOT be replayed on restart
        engine
            .store
            .add_event(&EventRow {
                id: "ev_stale_q".into(),
                instance_id: "inst1".into(),
                bot_id: "b1".into(),
                key: "k_old".into(),
                at: 50,
                disposition: EventDisposition::Queued,
                ..Default::default()
            })
            .unwrap();

        // Queued routine item whose run gets failed on startup should be pruned cleanly by load_persisted_inbox
        let old_run = RoutineRun {
            id: "run_old".into(),
            bot_id: "b1".into(),
            routine_id: "r1".into(),
            name: "Old".into(),
            state: "queued".into(),
            manual: false,
            summary: String::new(),
            started_at: 90,
            ended_at: None,
        };
        engine.store.save_run(&old_run).unwrap();
        let stale_item = Inbox {
            text: "<routine run=\"run_old\">stale</routine>".into(),
            events: vec![],
            wake: true,
            owner: false,
            trust: TurnTrust::External,
            workspaces: vec![],
            reviewing: vec![],
            run: Some("run_old".into()),
            db_id: None,
        };
        engine.store.add_inbox("b1", 90, &serde_json::to_string(&stale_item).unwrap()).unwrap();
        assert_eq!(engine.store.load_inbox().unwrap().len(), 2);
    }

    // Restart: new Store & Engine over same DB
    let store2 = Store::open(&db).unwrap();
    let engine2 = Engine::for_tests(store2);
    for mut r in engine2.store.open_runs().unwrap() {
        r.state = "failed".into();
        r.ended_at = Some(now_ms());
        engine2.store.save_run(&r).unwrap();
    }
    engine2.load_persisted_inbox();

    // Only the persisted event item remains; stale routine run was dropped and ev_stale_q ignored
    assert_eq!(engine2.store.load_inbox().unwrap().len(), 1);
    assert_eq!(engine2.bots.lock().unwrap().get("b1").unwrap().inbox.len(), 1);

    // Delivery failure preserves the bot_inbox row
    *engine2.rpc_mock.lock().unwrap() = Some(Arc::new(|_, _, _| bail!("transient error")));
    engine2.deliver("b1").await;
    assert_eq!(engine2.store.load_inbox().unwrap().len(), 1);
    assert_eq!(engine2.bots.lock().unwrap().get("b1").unwrap().inbox.len(), 1);

    // Delivery success removes the bot_inbox row
    *engine2.rpc_mock.lock().unwrap() = Some(Arc::new(|_, method, _| {
        assert_eq!(method, "session.send");
        Ok(json!({}))
    }));
    engine2.deliver("b1").await;
    assert!(engine2.store.load_inbox().unwrap().is_empty());
    assert!(engine2.bots.lock().unwrap().get("b1").unwrap().inbox.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_approve_only_executes_once() {
    let dir = std::env::temp_dir().join(format!("yi-bots-ap-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({"id": "b1", "name": "B", "bot": {"host": "local", "tool": "claude"}})).unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();
    engine
        .store
        .save_approval(&ApprovalRow {
            id: "ap1".into(),
            bot_id: "b1".into(),
            kind: "tool".into(),
            state: ApprovalState::Pending,
            instance_id: "missing-inst".into(),
            tool: Some("echo".into()),
            text: "Run tool".into(),
            created_at: 1,
            ..Default::default()
        })
        .unwrap();

    let (r1, r2) = tokio::join!(engine.decide("ap1", true, None), engine.decide("ap1", true, None));
    let oks = [r1.is_ok(), r2.is_ok()].into_iter().filter(|&x| x).count();
    assert_eq!(oks, 1);
    let err_msg = r1.err().or(r2.err()).unwrap().to_string();
    assert!(err_msg.contains("已经处理过"), "{err_msg}");
    assert_eq!(engine.store.approval("ap1").unwrap().state, ApprovalState::Approved);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn connector_upgrade_failure_rolls_back_old_version() {
    let dir = std::env::temp_dir().join(format!("yi-bots-upg-{}", short_id("t")));
    let conn_dir = dir.join("connectors");
    let _ = std::fs::create_dir_all(&conn_dir);

    let v1_manifest = br#"{"id":"demo","version":"1.0.0","api":"0.1","runtime":"wasm","name":{"zh":"demo","en":"Demo"},"capabilities":["trigger"]}"#.to_vec();
    let v2_manifest = br#"{"id":"demo","version":"2.0.0","api":"0.1","runtime":"wasm","name":{"zh":"demo","en":"Demo"},"capabilities":["trigger"]}"#.to_vec();
    let v1 = package::from_zip(&package::pack(&[("connector.json".into(), v1_manifest), ("connector.wasm".into(), b"\0asm-v1".to_vec())]).unwrap()).unwrap();
    let v2 = package::from_zip(&package::pack(&[("connector.json".into(), v2_manifest), ("connector.wasm".into(), b"broken-v2".to_vec())]).unwrap()).unwrap();

    package::install(&v1, &conn_dir).unwrap();
    let wasm = Wasm::new(&conn_dir, None).unwrap();
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests_with_wasm(store, Some(wasm.clone()));

    assert_eq!(wasm.installed("demo").unwrap().version, "1.0.0");
    assert!(engine.install(v2).await.is_err());
    assert_eq!(wasm.installed("demo").unwrap().version, "1.0.0");
    assert_eq!(std::fs::read(conn_dir.join("demo/connector.wasm")).unwrap(), b"\0asm-v1");
    assert!(!conn_dir.join(".demo.old").exists());
    assert!(!conn_dir.join(".demo.new").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn catch_up_paginates_backwards_resolves_boundary_call_and_stops_on_error() {
    let dir = std::env::temp_dir().join(format!("yi-bots-cu2-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({"id": "b1", "name": "B", "bot": {"host": "local", "tool": "claude"}})).unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();
    engine
        .store
        .save_task(&TaskRow {
            id: "t1".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s1".into()),
            state: TaskState::Working,
            title: "Catchup".into(),
            seen_seq: 1,
            created_at: 1,
            ..Default::default()
        })
        .unwrap();

    // Page 1 (latest) holds offline tool_result seq=4, whose matching tool_call is on page 2 at seq=2
    *engine.rpc_mock.lock().unwrap() = Some(Arc::new(|_, method, params| {
        assert_eq!(method, "session.history");
        if params.get("beforeSeq").is_none() {
            Ok(json!({
                "events": [{"seq": 4, "kind": "tool_result", "id": "c1", "output": format!("queued {OFFLINE_MARK}")}],
                "hasMore": true
            }))
        } else {
            Ok(json!({
                "events": [{
                    "seq": 2,
                    "kind": "tool_call",
                    "id": "c1",
                    "name": "mcp__yi_task__report",
                    "input": {"state": "ready", "summary": "page-2-report"}
                }],
                "hasMore": false
            }))
        }
    }));
    engine.catch_up_inner("t1").await.unwrap();
    let t1 = engine.store.task("t1").unwrap();
    assert_eq!(t1.seen_seq, 4);
    assert_eq!(t1.state, TaskState::Ready);
    assert_eq!(t1.last_report.unwrap()["summary"], "page-2-report");

    // Error on offline call stops before advancing seen_seq past the failed event
    engine
        .store
        .save_task(&TaskRow {
            id: "t2".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s2".into()),
            state: TaskState::Working,
            title: "ErrCatchup".into(),
            seen_seq: 1,
            created_at: 2,
            ..Default::default()
        })
        .unwrap();
    *engine.rpc_mock.lock().unwrap() = Some(Arc::new(|_, _, _| {
        Ok(json!({
            "events": [
                {"seq": 2, "kind": "tool_call", "id": "c_bad", "name": "mcp__yi_task__nonexistent", "input": {}},
                {"seq": 3, "kind": "tool_result", "id": "c_bad", "output": OFFLINE_MARK},
                {"seq": 4, "kind": "tool_call", "id": "c_ok", "name": "mcp__yi_task__report", "input": {"state": "ready", "summary": "later"}},
                {"seq": 5, "kind": "tool_result", "id": "c_ok", "output": OFFLINE_MARK}
            ],
            "hasMore": false
        }))
    }));
    assert!(engine.catch_up_inner("t2").await.is_err());
    let t2 = engine.store.task("t2").unwrap();
    assert!(t2.seen_seq < 3);
    assert_eq!(t2.state, TaskState::Working);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stop_task_interrupts_reviewing_and_tick_rechecks_after_await() {
    let dir = std::env::temp_dir().join(format!("yi-bots-st-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "b1",
        "name": "B",
        "enabled": false,
        "task": {"tool": "claude", "timeoutMinutes": 1},
        "bot": {"host": "local", "tool": "claude"}
    }))
    .unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();

    engine
        .store
        .save_task(&TaskRow {
            id: "t-rev".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s-rev".into()),
            state: TaskState::Reviewing,
            title: "Reviewing".into(),
            created_at: 1,
            ..Default::default()
        })
        .unwrap();
    let interrupted = Arc::new(Mutex::new(vec![]));
    let intr_log = interrupted.clone();
    *engine.rpc_mock.lock().unwrap() = Some(Arc::new(move |_, method, params| {
        if method == "session.interrupt" {
            intr_log.lock().unwrap().push(params["sessionId"].as_str().unwrap_or("").to_string());
        }
        Ok(json!({}))
    }));
    engine.stop_task("t-rev", None).await.unwrap();
    assert_eq!(interrupted.lock().unwrap().as_slice(), &["s-rev".to_string()]);
    let rev = engine.store.task("t-rev").unwrap();
    assert_eq!(rev.state, TaskState::Stopped);
    assert!(rev.hold);

    // Concurrent report -> ready during tick()'s session.interrupt await is preserved
    engine
        .store
        .save_task(&TaskRow {
            id: "t-race".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s-race".into()),
            state: TaskState::Working,
            title: "Race".into(),
            created_at: 1,
            started_at: Some(1),
            ..Default::default()
        })
        .unwrap();
    let eng_ref = Arc::downgrade(&engine);
    *engine.rpc_mock.lock().unwrap() = Some(Arc::new(move |_, method, _| {
        if method == "session.interrupt" {
            if let Some(e) = eng_ref.upgrade() {
                e.store
                    .update_task("t-race", |t| {
                        t.state = TaskState::Ready;
                        Ok(Some(()))
                    })
                    .unwrap();
            }
        }
        Ok(json!({}))
    }));
    engine.tick().await;
    assert_eq!(engine.store.task("t-race").unwrap().state, TaskState::Ready);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn report_after_stop_task_does_not_overwrite_stopped_state() {
    let dir = std::env::temp_dir().join(format!("yi-bots-stoprep-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "b1",
        "name": "B",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"}
    }))
    .unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();
    *engine.rpc_mock.lock().unwrap() = Some(Arc::new(|_, _, _| Ok(json!({}))));

    engine
        .store
        .save_task(&TaskRow {
            id: "t-stop".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s-stop".into()),
            state: TaskState::Working,
            title: "StopRace".into(),
            created_at: 1,
            ..Default::default()
        })
        .unwrap();
    engine.stop_task("t-stop", None).await.unwrap();
    let stopped = engine.store.task("t-stop").unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    assert!(stopped.hold);

    let res = engine
        .task_tool("t-stop", "report", json!({"state": "ready", "summary": "late report"}))
        .await
        .unwrap();
    assert!(res.as_str().unwrap_or("").contains("stopped"));
    let after = engine.store.task("t-stop").unwrap();
    assert_eq!(after.state, TaskState::Stopped);
    assert!(after.hold);
    assert!(after.last_report.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn attach_updates_event_and_task_atomically() {
    let dir = std::env::temp_dir().join(format!("yi-bots-att-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "b1",
        "name": "B",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"}
    }))
    .unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();
    let bot = engine.store.bot("b1").unwrap();

    engine
        .store
        .save_task(&TaskRow {
            id: "t-att".into(),
            bot_id: "b1".into(),
            host: "local".into(),
            session_id: Some("s-att".into()),
            state: TaskState::Working,
            manual: true,
            title: "AttachTarget".into(),
            created_at: 1,
            ..Default::default()
        })
        .unwrap();
    engine
        .store
        .add_event(&EventRow {
            id: "ev-att".into(),
            instance_id: "inst1".into(),
            bot_id: "b1".into(),
            key: "k-att".into(),
            thread: "th-att".into(),
            at: 10,
            disposition: EventDisposition::Queued,
            ..Default::default()
        })
        .unwrap();
    engine
        .store
        .add_event(&EventRow {
            id: "ev-bad".into(),
            instance_id: "inst1".into(),
            bot_id: "b1".into(),
            key: "k-bad".into(),
            thread: "th-bad".into(),
            at: 11,
            disposition: EventDisposition::Queued,
            ..Default::default()
        })
        .unwrap();

    let msg = engine
        .bot_tool(&bot, "attach", json!({"event_id": "ev-att", "task_id": "t-att"}))
        .await
        .unwrap();
    assert!(msg.as_str().unwrap_or("").contains("Recorded"));
    let ev = engine.store.event("ev-att").unwrap();
    assert_eq!(ev.disposition, EventDisposition::Attached);
    assert_eq!(ev.task_id.as_deref(), Some("t-att"));
    let task = engine.store.task("t-att").unwrap();
    assert_eq!(task.threads, vec!["th-att".to_string()]);
    assert_eq!(task.event_ids, vec!["ev-att".to_string()]);

    assert!(engine.bot_tool(&bot, "attach", json!({"event_id": "ev-bad", "task_id": "no-such-task"})).await.is_err());
    let ev_bad = engine.store.event("ev-bad").unwrap();
    assert_eq!(ev_bad.disposition, EventDisposition::Queued);
    assert!(ev_bad.task_id.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn bots_events_and_approvals_filter_parsing() {
    let dir = std::env::temp_dir().join(format!("yi-bots-flt-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);
    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "b1",
        "name": "B",
        "enabled": false,
        "bot": {"host": "local", "tool": "claude"}
    }))
    .unwrap();
    c.normalize();
    engine.store.save_bot(&c, 1).unwrap();

    engine
        .store
        .add_event(&EventRow {
            id: "ev1".into(),
            instance_id: "i1".into(),
            bot_id: "b1".into(),
            key: "k1".into(),
            at: 10,
            disposition: EventDisposition::Queued,
            ..Default::default()
        })
        .unwrap();
    engine
        .store
        .add_event(&EventRow {
            id: "ev2".into(),
            instance_id: "i1".into(),
            bot_id: "b1".into(),
            key: "k2".into(),
            at: 20,
            disposition: EventDisposition::Held,
            ..Default::default()
        })
        .unwrap();

    engine
        .store
        .save_approval(&ApprovalRow {
            id: "ap1".into(),
            bot_id: "b1".into(),
            kind: "reply".into(),
            state: ApprovalState::Pending,
            instance_id: "i1".into(),
            text: "one".into(),
            created_at: 10,
            ..Default::default()
        })
        .unwrap();
    engine
        .store
        .save_approval(&ApprovalRow {
            id: "ap2".into(),
            bot_id: "b1".into(),
            kind: "reply".into(),
            state: ApprovalState::Approved,
            instance_id: "i1".into(),
            text: "two".into(),
            created_at: 20,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(engine.command("bots.events", json!({"id": "b1"})).await.unwrap().as_array().unwrap().len(), 2);
    assert_eq!(engine.command("bots.events", json!({"id": "b1", "disposition": ""})).await.unwrap().as_array().unwrap().len(), 2);
    assert_eq!(engine.command("bots.events", json!({"id": "b1", "disposition": null})).await.unwrap().as_array().unwrap().len(), 2);
    let held = engine.command("bots.events", json!({"id": "b1", "disposition": "held"})).await.unwrap();
    assert_eq!(held.as_array().unwrap().len(), 1);
    assert_eq!(held[0]["id"], "ev2");
    assert!(engine.command("bots.events", json!({"id": "b1", "disposition": "bogus"})).await.is_err());

    assert_eq!(engine.command("bots.approvals", json!({"botId": "b1"})).await.unwrap().as_array().unwrap().len(), 2);
    assert_eq!(engine.command("bots.approvals", json!({"botId": "b1", "state": ""})).await.unwrap().as_array().unwrap().len(), 2);
    assert_eq!(engine.command("bots.approvals", json!({"botId": "b1", "state": null})).await.unwrap().as_array().unwrap().len(), 2);
    let pending = engine.command("bots.approvals", json!({"botId": "b1", "state": "pending"})).await.unwrap();
    assert_eq!(pending.as_array().unwrap().len(), 1);
    assert_eq!(pending[0]["id"], "ap1");
    assert!(engine.command("bots.approvals", json!({"botId": "b1", "state": "invalid"})).await.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_connector_install_and_lock_serialization_preserve_v1_and_clean_temps() {
    let dir = std::env::temp_dir().join(format!("yi-bots-conc-{}", short_id("t")));
    let conn_dir = dir.join("connectors");
    let _ = std::fs::create_dir_all(&conn_dir);

    let mk = |ver: &str, bytes: &[u8]| {
        let manifest = format!(
            r#"{{"id":"demo","version":"{ver}","api":"0.1","runtime":"wasm","name":{{"zh":"demo","en":"Demo"}},"capabilities":["trigger"]}}"#
        );
        package::from_zip(&package::pack(&[("connector.json".into(), manifest.into_bytes()), ("connector.wasm".into(), bytes.to_vec())]).unwrap()).unwrap()
    };

    let v1 = mk("1.0.0", b"\0asm-v1");
    let v2 = mk("2.0.0", b"broken-v2");
    let v3 = mk("3.0.0", b"broken-v3");

    package::install(&v1, &conn_dir).unwrap();
    let wasm = Wasm::new(&conn_dir, None).unwrap();
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests_with_wasm(store, Some(wasm.clone()));

    // Per-connector lock serializes concurrent async mutations for the same id.
    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let g1 = engine.lock_connector("demo").await;
    let e2 = engine.clone();
    let o2 = order.clone();
    let waiter = tokio::spawn(async move {
        let _g2 = e2.lock_connector("demo").await;
        o2.lock().unwrap().push("second");
    });
    tokio::task::yield_now().await;
    order.lock().unwrap().push("first");
    drop(g1);
    waiter.await.unwrap();
    assert_eq!(*order.lock().unwrap(), vec!["first", "second"]);

    // Overlapping installs against the same connector id serialize safely and clean up all temp dirs.
    let (r2, r3) = tokio::join!(engine.install(v2), engine.install(v3));
    assert!(r2.is_err());
    assert!(r3.is_err());
    assert_eq!(wasm.installed("demo").unwrap().version, "1.0.0");
    assert_eq!(std::fs::read(conn_dir.join("demo/connector.wasm")).unwrap(), b"\0asm-v1");
    let leftovers: Vec<_> = std::fs::read_dir(&conn_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".demo.old") || n.starts_with(".demo.new"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let _ = std::fs::remove_dir_all(&dir);
}
