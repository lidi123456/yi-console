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
    let long = "\u{2605}".repeat(REPORT_CHARS + 10);
    let c = clip(&long);
    assert!(c.starts_with(&"\u{2605}".repeat(REPORT_CHARS)));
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
    assert_eq!(kit_dir("C:\\w\\t1", None), "C:\\w\\t1/yi-connector-kit");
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
    assert_eq!(default_name("Summarize yesterday's commits every morning"), "Summarize yester…");
    assert_eq!(default_name("Fix bug\u{3002}\nIgnore the rest"), "Fix bug");
    assert_eq!(default_name("Fix bug.\nIgnore the rest"), "Fix bug");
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
    c2.sops = vec![crate::config::Sop { id: "s1".into(), name: "Daily".into(), when: "9am".into(), how: "check".into(), ..Default::default() }];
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
    let err = r1.err().or(r2.err()).unwrap();
    assert_eq!(yi_client::error_code(&err), Some(yi_proto::error_codes::CONFLICT));
    assert_eq!(yi_client::error_detail(&err).map(|d| d.key), Some("bots.approvalAlreadyHandled".into()));
    assert!(err.to_string().contains("already been handled"), "{err}");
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

#[tokio::test]
async fn versioned_sops_guides_zero_restart_bot_sync_and_live_task_self_heal() {
    let dir = std::env::temp_dir().join(format!("yi-bots-sopver-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);

    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "DutyBot",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "workspaces": [{"host": "local", "cwd": "/repo", "name": "app"}],
        "sops": [{
            "id": "s1",
            "name": "Fix Bug",
            "when": "bug issue",
            "how": "investigate then patch",
            "delivery": "run unit tests",
            "references": [{"slug": "pr-checklist", "title": "PR Checklist", "when": "before ready", "content": "- attach logs"}]
        }]
    }))
    .unwrap();
    c.normalize();
    let saved1 = engine.save_with(c, "create", false).await.unwrap();
    let bid = saved1.id.clone();
    assert_eq!(saved1.sops[0].version, 1);
    engine
        .store
        .set_bot_session(&bid, Some(&crate::store::SessionRef { host: "local".into(), session_id: "bot-sid".into() }))
        .unwrap();

    // Recording RPC calls proves editing SOPs does NOT call session.setSystemPrompt (zero restart / KV cache preserved)
    let rpc_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let log_ref = rpc_log.clone();
    *engine.rpc_mock.lock().unwrap() = Some(std::sync::Arc::new(move |_, method, params| {
        log_ref.lock().unwrap().push((method.to_string(), params));
        Ok(json!({}))
    }));

    // Create a working task pinned to s1 v1
    engine
        .store
        .save_task(&TaskRow {
            id: "t-live".into(),
            bot_id: bid.clone(),
            host: "local".into(),
            session_id: Some("task-sid".into()),
            state: TaskState::Working,
            title: "Fix #1".into(),
            workspace: "/repo".into(),
            cwd: "/wt/t1".into(),
            spec: json!({"mode": "worktree", "sop": "s1", "sopName": "Fix Bug", "sopVersion": 1}),
            created_at: 1,
            started_at: Some(1),
            ..Default::default()
        })
        .unwrap();

    // Owner updates SOP s1 (v1 -> v2) while Bot and task are active
    let mut c2 = saved1.clone();
    c2.sops[0].delivery = "run unit tests + check rollback flag".into();
    let saved2 = engine.save_with(c2, "bot", true).await.unwrap();
    tokio::task::yield_now().await;
    assert_eq!(saved2.sops[0].version, 2);

    // Bot receives a non-waking <sops-updated> item and ZERO setSystemPrompt RPC calls
    assert!(!rpc_log.lock().unwrap().iter().any(|(m, _)| m == "session.setSystemPrompt"));
    {
        let bots = engine.bots.lock().unwrap();
        let inbox = &bots.get(&bid).unwrap().inbox;
        assert!(inbox.iter().any(|i| !i.wake && i.text.contains("<sops-updated") && i.text.contains("v1 -> v2")));
    }

    // Preview exposes Thin Stub + on-demand guides + sopsL0
    let preview = engine.command("bots.preview", json!({"bot": saved2})).await.unwrap();
    assert!(preview["sopsL0"].as_str().unwrap().contains("[v2]"));
    assert!(preview["guides"].as_array().unwrap().iter().any(|g| g["topic"] == "config"));
    assert!(preview["taskGuides"].as_array().unwrap().iter().any(|g| g["topic"] == "connector"));
    assert!(preview["stats"]["savedPercent"].as_u64().unwrap() > 0);

    // Bot calls bot_guide (manual + progressive action directory) & bot_call(sop_get)
    let bot_row = engine.store.bot(&bid).unwrap();
    let bg = engine.bot_tool(&bot_row, "bot_guide", json!({"topic": "config"})).await.unwrap();
    assert!(bg["content"].as_str().unwrap().contains("Four-Layer Knowledge Split"));
    let bg_dir = engine.bot_tool(&bot_row, "bot_guide", json!({})).await.unwrap();
    assert!(bg_dir["content"].as_str().unwrap().contains("spawn_task"));
    let bg_act = engine.bot_tool(&bot_row, "bot_guide", json!({"action": "spawn_task"})).await.unwrap();
    assert!(bg_act["inputSchema"]["properties"].get("title").is_some());
    let bs = engine
        .bot_tool(
            &bot_row,
            "bot_call",
            json!({"action": "sop_get", "args": {"id": "s1", "reference": "pr-checklist"}}),
        )
        .await
        .unwrap();
    assert_eq!(bs["version"], 2);
    assert!(bs["reference"]["content"].as_str().unwrap().contains("attach logs"));

    // Sending a message to the running task injects <sop-updated> once and avoids spamming before sop_get
    let mut t = engine.store.task("t-live").unwrap();
    engine.send_to_task(&mut t, "please check status".into()).await.unwrap();
    engine.send_to_task(&mut t, "second ping".into()).await.unwrap();
    let sends: Vec<String> = rpc_log
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "session.send")
        .map(|(_, p)| p["text"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(sends.len(), 2);
    assert!(sends[0].contains("<sop-updated id=\"s1\"") && sends[0].contains("from=\"v1\" to=\"v2\""));
    assert!(!sends[1].contains("<sop-updated"));

    // Task calls task_call(sop_get) (omitting id defaults to bound SOP) and syncs its sopVersion to 2
    let ts = engine.task_tool("t-live", "task_call", json!({"action": "sop_get", "args": {}})).await.unwrap();
    assert_eq!(ts["version"], 2);
    assert!(ts["delivery"].as_str().unwrap().contains("rollback flag"));
    assert_eq!(engine.store.task("t-live").unwrap().spec["sopVersion"], 2);

    let tg_dir = engine.task_tool("t-live", "task_guide", json!({})).await.unwrap();
    assert!(tg_dir["content"].as_str().unwrap().contains("report"));
    let tg = engine.task_tool("t-live", "task_guide", json!({"topic": "work"})).await.unwrap();
    assert!(tg["content"].as_str().unwrap().contains("Windows UTF-8"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn task_sop_get_scopes_strictly_and_references_do_not_advance_version() {
    let dir = std::env::temp_dir().join(format!("yi-bots-sopscope-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);

    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "ScopeBot",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "sops": [
            {
                "id": "s1",
                "name": "Fix Bug",
                "when": "bug",
                "how": "investigate",
                "delivery": "tests",
                "references": [{"slug": "pr-checklist", "title": "PR Checklist", "when": "before ready", "content": "- attach logs"}]
            },
            {
                "id": "s2",
                "name": "Deploy Prod",
                "when": "release",
                "how": "run deploy",
                "delivery": "verify health"
            }
        ]
    }))
    .unwrap();
    c.normalize();
    let saved1 = engine.save_with(c, "create", false).await.unwrap();
    let bid = saved1.id.clone();

    engine
        .store
        .save_task(&TaskRow {
            id: "t-unbound".into(),
            bot_id: bid.clone(),
            host: "local".into(),
            session_id: Some("sid-unbound".into()),
            state: TaskState::Working,
            title: "Adhoc".into(),
            spec: json!({"mode": "scratch"}),
            created_at: 1,
            started_at: Some(1),
            ..Default::default()
        })
        .unwrap();
    engine
        .store
        .save_task(&TaskRow {
            id: "t-bound".into(),
            bot_id: bid.clone(),
            host: "local".into(),
            session_id: Some("sid-bound".into()),
            state: TaskState::Working,
            title: "Bound".into(),
            spec: json!({"mode": "scratch", "sop": "s1", "sopVersion": 1, "sopNotifiedVersion": 1}),
            created_at: 2,
            started_at: Some(2),
            ..Default::default()
        })
        .unwrap();

    // Unbound task cannot omit id to list SOPs or read any other SOP
    assert!(engine.task_tool("t-unbound", "sop_get", json!({})).await.is_err());
    assert!(engine.task_tool("t-unbound", "sop_get", json!({"id": "s1"})).await.is_err());

    // Bound task cannot read s2
    assert!(engine.task_tool("t-bound", "sop_get", json!({"id": "s2"})).await.is_err());

    // Update s1 to v2; reading only a reference page must NOT advance sopVersion / sopNotifiedVersion
    let mut c2 = saved1.clone();
    c2.sops[0].delivery = "tests + rollback notes".into();
    let saved2 = engine.save_with(c2, "bot", false).await.unwrap();
    assert_eq!(saved2.sops[0].version, 2);

    let ref_res = engine
        .task_tool("t-bound", "sop_get", json!({"id": "s1", "reference": "pr-checklist"}))
        .await
        .unwrap();
    assert_eq!(ref_res["reference"]["slug"], "pr-checklist");
    let t_after_ref = engine.store.task("t-bound").unwrap();
    assert_eq!(t_after_ref.spec["sopVersion"], 1);
    assert_eq!(t_after_ref.spec["sopNotifiedVersion"], 1);

    // Full sop_get advances both versions to 2
    let full_res = engine.task_tool("t-bound", "sop_get", json!({"id": "Fix Bug"})).await.unwrap();
    assert_eq!(full_res["version"], 2);
    let t_after_full = engine.store.task("t-bound").unwrap();
    assert_eq!(t_after_full.spec["sopVersion"], 2);
    assert_eq!(t_after_full.spec["sopNotifiedVersion"], 2);

    // Disabling bound SOP denies further task sop_get reads
    let mut c3 = saved2.clone();
    c3.sops[0].enabled = false;
    engine.save_with(c3, "form", false).await.unwrap();
    assert!(engine.task_tool("t-bound", "sop_get", json!({})).await.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn send_to_task_migrates_client_mcp_and_preserves_notified_version_on_send_failure() {
    let dir = std::env::temp_dir().join(format!("yi-bots-taskmig-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);

    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "MigBot",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "sops": [{"id": "s1", "name": "Fix", "when": "bug", "how": "patch", "delivery": "test"}]
    }))
    .unwrap();
    c.normalize();
    let saved1 = engine.save_with(c, "create", false).await.unwrap();
    let bid = saved1.id.clone();

    engine
        .store
        .save_task(&TaskRow {
            id: "t-old".into(),
            bot_id: bid.clone(),
            host: "local".into(),
            session_id: Some("sid-old".into()),
            state: TaskState::Working,
            title: "Pre-upgrade task".into(),
            spec: json!({"mode": "scratch", "sop": "s1", "sopVersion": 1, "sopNotifiedVersion": 1}),
            created_at: 1,
            started_at: Some(1),
            ..Default::default()
        })
        .unwrap();

    // Update SOP to v2
    let mut c2 = saved1.clone();
    c2.sops[0].delivery = "test + logs".into();
    engine.save_with(c2, "bot", false).await.unwrap();

    let rpc_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let fail_send = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let log_ref = rpc_log.clone();
    let fail_ref = fail_send.clone();
    *engine.rpc_mock.lock().unwrap() = Some(std::sync::Arc::new(move |_, method, params| {
        log_ref.lock().unwrap().push((method.to_string(), params));
        if method == "session.send" && fail_ref.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("host offline during send");
        }
        Ok(json!({}))
    }));

    // First send_to_task fails on session.send: setClientMcp ran BEFORE session.send, and sopNotifiedVersion stays 1
    let mut t = engine.store.task("t-old").unwrap();
    assert!(engine.send_to_task(&mut t, "ping".into()).await.is_err());
    {
        let log = rpc_log.lock().unwrap();
        let set_idx = log.iter().position(|(m, _)| m == "session.setClientMcp").expect("setClientMcp should run");
        let send_idx = log.iter().position(|(m, _)| m == "session.send").expect("session.send should run");
        assert!(set_idx < send_idx);
        let tools = log[set_idx].1["clientMcp"][0]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert!(tools.iter().any(|tool| tool["name"] == "task_guide"));
        assert!(tools.iter().any(|tool| tool["name"] == "task_call"));
        let snap: serde_json::Value =
            serde_json::from_str(log[set_idx].1["clientMcp"][0]["offline"]["task_call:sop_get"].as_str().unwrap())
                .unwrap();
        assert_eq!(snap["version"], 2);
        let legacy_snap: serde_json::Value =
            serde_json::from_str(log[set_idx].1["clientMcp"][0]["offline"]["sop_get"].as_str().unwrap()).unwrap();
        assert_eq!(legacy_snap["version"], 2);
    }
    assert_eq!(engine.store.task("t-old").unwrap().spec["sopNotifiedVersion"], 1);

    // Retry after host comes back: <sop-updated> must still be sent, and only now does sopNotifiedVersion advance to 2
    fail_send.store(false, std::sync::atomic::Ordering::SeqCst);
    rpc_log.lock().unwrap().clear();
    let mut t = engine.store.task("t-old").unwrap();
    engine.send_to_task(&mut t, "retry".into()).await.unwrap();
    {
        let log = rpc_log.lock().unwrap();
        let send = log.iter().find(|(m, _)| m == "session.send").unwrap();
        assert!(send.1["text"].as_str().unwrap().contains("<sop-updated id=\"s1\""));
    }
    assert_eq!(engine.store.task("t-old").unwrap().spec["sopNotifiedVersion"], 2);

    // Subsequent send must not resend <sop-updated>
    rpc_log.lock().unwrap().clear();
    let mut t = engine.store.task("t-old").unwrap();
    engine.send_to_task(&mut t, "third".into()).await.unwrap();
    assert!(!rpc_log
        .lock()
        .unwrap()
        .iter()
        .any(|(m, p)| m == "session.send" && p["text"].as_str().unwrap_or("").contains("<sop-updated")));

    // Host reconnect migrates another unsynced active task via host_status
    engine
        .store
        .save_task(&TaskRow {
            id: "t-reconn".into(),
            bot_id: bid.clone(),
            host: "local".into(),
            session_id: Some("sid-reconn".into()),
            state: TaskState::Working,
            title: "Reconnect task".into(),
            spec: json!({"mode": "scratch", "sop": "s1", "sopVersion": 2}),
            created_at: 2,
            started_at: Some(2),
            ..Default::default()
        })
        .unwrap();
    rpc_log.lock().unwrap().clear();
    engine.host_status("local", &json!({"status": "connected"}));
    let mut migrated = false;
    for _ in 0..40 {
        if rpc_log
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "session.setClientMcp" && p["sessionId"] == "sid-reconn")
        {
            migrated = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(migrated, "host_status reconnect should call session.setClientMcp for active task");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_save_with_assigns_distinct_sop_versions_in_commit_order() {
    let dir = std::env::temp_dir().join(format!("yi-bots-concsave-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Arc::new(Engine::for_tests(store));

    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "ConcBot",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "sops": [{"id": "s1", "name": "Fix", "when": "bug", "how": "patch", "delivery": "v1"}]
    }))
    .unwrap();
    c.normalize();
    let saved1 = engine.save_with(c, "create", false).await.unwrap();
    engine
        .store
        .set_bot_session(&saved1.id, Some(&SessionRef { host: "local".into(), session_id: "bot-sid".into() }))
        .unwrap();

    let mut c_a = saved1.clone();
    c_a.sops[0].delivery = "v2-alpha".into();
    let mut c_b = saved1.clone();
    c_b.sops[0].delivery = "v2-beta".into();

    let (res_a, res_b) = tokio::join!(
        engine.save_with(c_a, "form", false),
        engine.save_with(c_b, "bot", false)
    );
    let a = res_a.unwrap();
    let b = res_b.unwrap();
    let mut vers = vec![a.sops[0].version, b.sops[0].version];
    vers.sort();
    assert_eq!(vers, vec![2, 3]);
    assert_eq!(engine.store.bot(&saved1.id).unwrap().config.sops[0].version, 3);

    let bots = engine.bots.lock().unwrap();
    let updates: Vec<String> = bots
        .get(&saved1.id)
        .unwrap()
        .inbox
        .iter()
        .filter(|i| i.text.starts_with("<sops-updated"))
        .map(|i| i.text.clone())
        .collect();
    assert_eq!(updates.len(), 2);
    assert!(updates[0].contains("v1 -> v2"), "first update should be v1 -> v2: {:?}", updates);
    assert!(updates[1].contains("v2 -> v3"), "second update should be v2 -> v3: {:?}", updates);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn existing_bot_session_syncs_sops_on_reuse_pause_resume_and_bots_send() {
    let dir = std::env::temp_dir().join(format!("yi-bots-botsync-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);

    let mut c: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "SyncBot",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "sops": [{"id": "s1", "name": "Fix", "when": "bug", "how": "patch", "delivery": "tests"}]
    }))
    .unwrap();
    c.normalize();
    let saved1 = engine.save_with(c, "create", false).await.unwrap();
    let bid = saved1.id.clone();
    engine
        .store
        .set_bot_session(&bid, Some(&SessionRef { host: "local".into(), session_id: "bot-sid".into() }))
        .unwrap();

    let rpc_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let fail_send = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let log_ref = rpc_log.clone();
    let fail_ref = fail_send.clone();
    *engine.rpc_mock.lock().unwrap() = Some(std::sync::Arc::new(move |_, method, params| {
        log_ref.lock().unwrap().push((method.to_string(), params));
        if method == "session.send" && fail_ref.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("transient send failure");
        }
        Ok(json!({"id": "bot-sid", "status": "idle"}))
    }));

    // 1. Pre-upgrade Bot session lacks `bot_sops_synced` KV: reusing it via ensure_session marks `sops_due`
    engine.ensure_session(&bid).await.unwrap();
    assert!(engine.bots.lock().unwrap().get(&bid).unwrap().sops_due);

    // 2. Push a waking external event AND notes_due; slash commands bypass prefixing, failed send rolls back
    engine.store.set_notes(&bid, "Remember SLA").unwrap();
    engine.bots.lock().unwrap().get_mut(&bid).unwrap().notes_due = true;
    engine.push_trusted(&bid, "<event source=\"gh\">issue opened</event>".into(), true, TurnTrust::External);

    engine
        .command("bots.send", json!({"botId": bid, "sessionId": "bot-sid", "text": "/compact"}))
        .await
        .unwrap();
    {
        let log = rpc_log.lock().unwrap();
        let last_send = log.iter().rfind(|(m, _)| m == "session.send").unwrap();
        assert_eq!(last_send.1["text"], "/compact");
        assert!(last_send.1.get("origin").is_none());
    }
    assert!(engine.bots.lock().unwrap().get(&bid).unwrap().sops_due);

    fail_send.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(engine
        .command("bots.send", json!({"botId": bid, "sessionId": "bot-sid", "text": "hello bot"}))
        .await
        .is_err());
    {
        let bots = engine.bots.lock().unwrap();
        let rt = bots.get(&bid).unwrap();
        assert!(rt.notes_due);
        assert!(rt.sops_due);
        assert_eq!(rt.inbox.len(), 1);
    }

    // Successful owner send attaches <notes> + <sops>, sets origin = "bot-owner", leaves waking <event> queued
    fail_send.store(false, std::sync::atomic::Ordering::SeqCst);
    rpc_log.lock().unwrap().clear();
    engine
        .command("bots.send", json!({"botId": bid, "sessionId": "bot-sid", "text": "hello bot"}))
        .await
        .unwrap();
    {
        let log = rpc_log.lock().unwrap();
        let send = log.iter().find(|(m, _)| m == "session.send").unwrap();
        let txt = send.1["text"].as_str().unwrap();
        assert_eq!(send.1["origin"], "bot-owner");
        assert!(txt.contains("<notes>\nYour notes from before:\nRemember SLA\n</notes>"));
        assert!(txt.contains("<sops>"));
        assert!(txt.ends_with("\n\nhello bot"));
    }
    assert_eq!(engine.bots.lock().unwrap().get(&bid).unwrap().inbox.len(), 1);
    assert_eq!(engine.sops_sync_needed(&bid, "bot-sid", &saved1.sops), (false, false));

    // 3. Clear SOPs while paused, re-enable, and verify next owner send delivers `<sops-updated summary="cleared">`
    let mut paused = engine.store.bot(&bid).unwrap().config;
    paused.enabled = false;
    let paused = engine.save_with(paused, "form", false).await.unwrap();
    let mut cleared = paused.clone();
    cleared.sops.clear();
    let mut resumed = engine.save_with(cleared, "form", false).await.unwrap();
    resumed.enabled = true;
    engine.save_with(resumed, "form", false).await.unwrap();

    rpc_log.lock().unwrap().clear();
    engine
        .command("bots.send", json!({"botId": bid, "sessionId": "bot-sid", "text": "after resume"}))
        .await
        .unwrap();
    {
        let log = rpc_log.lock().unwrap();
        let send = log.iter().find(|(m, _)| m == "session.send").unwrap();
        let txt = send.1["text"].as_str().unwrap();
        assert_eq!(send.1["origin"], "bot-owner");
        assert!(txt.contains("<sops-updated summary=\"cleared\">"));
        assert!(txt.ends_with("\n\nafter resume"));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn bots_send_routes_codex_skills_with_sync_blocks_and_defers_non_codex_slash() {
    let dir = std::env::temp_dir().join(format!("yi-bots-skill-route-{}", short_id("t")));
    let _ = std::fs::create_dir_all(&dir);
    let store = Store::open(&dir.join("bots.db")).unwrap();
    let engine = Engine::for_tests(store);

    let rpc_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let log_ref = rpc_log.clone();
    *engine.rpc_mock.lock().unwrap() = Some(std::sync::Arc::new(move |_, method, params| {
        log_ref.lock().unwrap().push((method.to_string(), params));
        Ok(json!({"id": "bot-sid", "status": "idle"}))
    }));

    // 1. Codex Bot: built-in control commands bypass sync blocks, whereas /<skill> carries them cleanly
    let mut codex_cfg: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "CodexSkillBot",
        "enabled": true,
        "bot": {"host": "local", "tool": "codex"},
        "sops": [{"id": "s1", "name": "Ops", "when": "alert", "how": "check", "delivery": "report"}]
    }))
    .unwrap();
    codex_cfg.normalize();
    let codex_bot = engine.save_with(codex_cfg, "create", false).await.unwrap();
    engine
        .store
        .set_bot_session(&codex_bot.id, Some(&SessionRef { host: "local".into(), session_id: "codex-sid".into() }))
        .unwrap();
    engine.store.set_notes(&codex_bot.id, "Keep logs").unwrap();
    {
        let mut bots = engine.bots.lock().unwrap();
        let rt = bots.entry(codex_bot.id.clone()).or_default();
        rt.notes_due = true;
        rt.sops_due = true;
    }

    for ctrl in ["/compact", "/review branch main", "/init"] {
        rpc_log.lock().unwrap().clear();
        engine
            .command("bots.send", json!({"botId": codex_bot.id, "sessionId": "codex-sid", "text": ctrl}))
            .await
            .unwrap();
        let log = rpc_log.lock().unwrap();
        let send = log.iter().rfind(|(m, _)| m == "session.send").unwrap();
        assert_eq!(send.1["text"], ctrl);
        assert!(send.1.get("origin").is_none());
    }
    assert!(engine.bots.lock().unwrap().get(&codex_bot.id).unwrap().notes_due);
    assert!(engine.bots.lock().unwrap().get(&codex_bot.id).unwrap().sops_due);

    rpc_log.lock().unwrap().clear();
    engine
        .command("bots.send", json!({"botId": codex_bot.id, "sessionId": "codex-sid", "text": "/my-skill run audit"}))
        .await
        .unwrap();
    {
        let log = rpc_log.lock().unwrap();
        let send = log.iter().rfind(|(m, _)| m == "session.send").unwrap();
        let txt = send.1["text"].as_str().unwrap();
        assert_eq!(send.1["origin"], "bot-owner");
        assert!(txt.contains("<notes>\nYour notes from before:\nKeep logs\n</notes>"));
        assert!(txt.contains("<sops>"));
        assert!(txt.ends_with("\n\n/my-skill run audit"));
    }
    assert!(!engine.bots.lock().unwrap().get(&codex_bot.id).unwrap().notes_due);

    // 2. Non-Codex (Claude) Bot: both /compact and /<skill> keep leading `/` at char 0 and defer sync blocks
    let mut claude_cfg: BotConfig = serde_json::from_value(json!({
        "id": "",
        "name": "ClaudeSkillBot",
        "enabled": true,
        "bot": {"host": "local", "tool": "claude"},
        "sops": [{"id": "s1", "name": "Ops", "when": "alert", "how": "check", "delivery": "report"}]
    }))
    .unwrap();
    claude_cfg.normalize();
    let claude_bot = engine.save_with(claude_cfg, "create", false).await.unwrap();
    engine
        .store
        .set_bot_session(&claude_bot.id, Some(&SessionRef { host: "local".into(), session_id: "claude-sid".into() }))
        .unwrap();
    engine.store.set_notes(&claude_bot.id, "Claude note").unwrap();
    {
        let mut bots = engine.bots.lock().unwrap();
        let rt = bots.entry(claude_bot.id.clone()).or_default();
        rt.notes_due = true;
        rt.sops_due = true;
    }

    rpc_log.lock().unwrap().clear();
    engine
        .command("bots.send", json!({"botId": claude_bot.id, "sessionId": "claude-sid", "text": "/my-skill run audit"}))
        .await
        .unwrap();
    {
        let log = rpc_log.lock().unwrap();
        let send = log.iter().rfind(|(m, _)| m == "session.send").unwrap();
        assert_eq!(send.1["text"], "/my-skill run audit");
        assert!(send.1.get("origin").is_none());
    }
    assert!(engine.bots.lock().unwrap().get(&claude_bot.id).unwrap().notes_due);
    assert!(engine.bots.lock().unwrap().get(&claude_bot.id).unwrap().sops_due);

    let _ = std::fs::remove_dir_all(&dir);
}
